//! Native Microsoft 365 Outlook observation adapter (`graph_messages_delta_v1`,
//! Revision 2 §2.0, S16).
//!
//! Invoked strictly via internal `io.magnus/observe` (never listed in
//! `tools/list` or callable via `tools/call`).
//!
//! Guarantees:
//! - Uses per-folder message delta (`/v1.0/me/mailFolders/{folder}/messages/delta`)
//!   with `Prefer: IdType="ImmutableId"` consistently on initial, continuation,
//!   and follow-up calls.
//! - Follows opaque `@odata.nextLink` through empty pages until `@odata.deltaLink`.
//! - Strictly validates approved Microsoft Graph origin (`https://graph.microsoft.com`)
//!   and mailbox path (`/v1.0/me/mailFolders/`) before following ANY link; rejects
//!   foreign or out-of-scope links with zero wrong-origin requests and an explicit
//!   `foreign_link` gap.
//! - Handles folder moves (`@removed` with `reason: "changed"`), deletions
//!   (`@removed` with `reason: "deleted"`), repeated/out-of-order updates,
//!   HTTP 410 expired/reset delta tokens (full resync + `history_lost` gap),
//!   and processing lag.
//! - Always sets `completeness_basis = "eventual_delta"` (or `"incomplete"` when
//!   gaps occur) so complete deltas alone never certify strict negative absence.

use crate::outlook::API;
use magnus_brokered_kit::observe::{ChangeV1, CoverageGap, ObservationPageV1, ObserveV1, ADAPTER_GRAPH_MESSAGES_DELTA_V1};
use magnus_brokered_kit::{exchange_with_headers, https, Failure};
use magnus_brokered_microsoft::{addresses, enc, HOST};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// Approved Graph origin for `@odata.nextLink` and `@odata.deltaLink`.
const GRAPH_ORIGIN: &str = "https://graph.microsoft.com";
/// Required path prefix ensuring links remain strictly within the signed-in mailbox's folders.
const MAIL_FOLDERS_PREFIX: &str = "/v1.0/me/mailFolders/";
/// Header required on every initial, continuation, and hydration request for stable immutable IDs.
pub(crate) const PREFER_IMMUTABLE_ID: (&str, &str) = ("Prefer", "IdType=\"ImmutableId\"");
/// Maximum `@odata.nextLink` continuation pages followed in one round.
const MAX_DELTA_PAGES: usize = 64;

const DELTA_SELECT: &str =
    "id,changeKey,conversationId,internetMessageId,receivedDateTime,lastModifiedDateTime,from,toRecipients,ccRecipients,replyTo,isDraft,parentFolderId,subject,bodyPreview,internetMessageHeaders";

/// Raw HTTP response from Microsoft Graph for observation.
pub(crate) struct GraphReply {
    pub(crate) status: u16,
    pub(crate) json: Value,
    pub(crate) retry_after: Option<String>,
}

/// Abstract Graph GET transport carrying `(path, headers)` so S16 tests verify
/// both `Prefer: IdType="ImmutableId"` and zero wrong-origin requests.
pub(crate) type GraphGet<'a> = dyn FnMut(&str, &[(&str, &str)]) -> Result<GraphReply, Failure> + 'a;

fn now_iso_ms() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

/// Validate a Graph `@odata.nextLink`, `@odata.deltaLink`, or persisted checkpoint.
/// Accepts ONLY `https://graph.microsoft.com/v1.0/me/mailFolders/...` (or already-stripped
/// `/v1.0/me/mailFolders/...`) with no path traversal, fragment, whitespace, or control chars.
/// Returns the validated request path starting with `/v1.0/me/mailFolders/`.
pub(crate) fn validate_graph_link(link: &str) -> Result<String, String> {
    let s = link.trim();
    if s.is_empty() || s.bytes().any(|b| b <= 0x20 || b == b'#' || b == b'\\') {
        return Err("Graph link contains forbidden characters".into());
    }
    let path = if let Some(rest) = s.strip_prefix(GRAPH_ORIGIN) {
        rest
    } else if s.starts_with('/') {
        s
    } else {
        return Err(format!("foreign or non-HTTPS Graph link refused: {s}"));
    };
    if !path.starts_with(MAIL_FOLDERS_PREFIX) {
        return Err(format!("out-of-scope Graph mailbox path refused: {path}"));
    }
    if path.contains("..") || path.contains('@') {
        return Err(format!("unsafe Graph path traversal refused: {path}"));
    }
    Ok(path.to_string())
}

fn live_graph_get(path: &str, headers: &[(&str, &str)], token: &str) -> Result<GraphReply, Failure> {
    let s = https(&format!("{HOST}:443")).map_err(|e| Failure::NotDone(format!("{e}. Nothing was changed.")))?;
    let r = exchange_with_headers(s, "GET", HOST, path, token, headers, None).map_err(Failure::NotDone)?;
    let retry_after = r.header("retry-after").map(String::from);
    if r.status == 410 || r.status == 429 || r.status == 503 {
        let json = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        return Ok(GraphReply { status: r.status, json, retry_after });
    }
    if r.status >= 400 {
        return Err(API.explain(&r, false));
    }
    let json = API.json(&r.body, false)?;
    Ok(GraphReply { status: r.status, json, retry_after })
}

/// Entry point registered with `magnus_brokered_kit::serve_with_observer`.
pub(crate) fn observe(req_val: &Value, token: &str) -> Result<Value, Failure> {
    let req = ObserveV1::from_value(req_val).map_err(Failure::NotDone)?;
    let page = observe_with(&req, &mut |path, headers| live_graph_get(path, headers, token))?;
    Ok(page.to_value())
}

fn fetch_self_addresses(get: &mut GraphGet) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Ok(resp) = get("/v1.0/me?$select=mail,userPrincipalName,otherMails", &[PREFER_IMMUTABLE_ID]) {
        if resp.status < 400 {
            for k in ["mail", "userPrincipalName"] {
                if let Some(a) = resp.json[k].as_str().map(str::trim).filter(|s| s.contains('@')) {
                    out.insert(a.to_ascii_lowercase());
                }
            }
            for a in resp.json["otherMails"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                if a.contains('@') {
                    out.insert(a.trim().to_ascii_lowercase());
                }
            }
        }
    }
    out
}

fn header_val(m: &Value, name: &str) -> Option<String> {
    m["internetMessageHeaders"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .and_then(|h| h["value"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn initial_delta_path(selector: &Value) -> String {
    let folder = selector["folder"].as_str().filter(|s| !s.is_empty()).unwrap_or("inbox");
    format!("{MAIL_FOLDERS_PREFIX}{}/messages/delta?$select={}", enc(folder), enc(DELTA_SELECT))
}

fn is_token_reset_error(reply: &GraphReply) -> bool {
    if reply.status == 410 {
        return true;
    }
    let code = reply.json["error"]["code"].as_str().unwrap_or_default().to_ascii_lowercase();
    matches!(code.as_str(), "syncstatenotfound" | "syncstateinvalid" | "resyncrequired" | "errorinvalidwatermark")
}

fn normalize_item(m: &Value, self_addrs: &BTreeSet<String>, gaps: &mut Vec<CoverageGap>) -> Option<ChangeV1> {
    let id = m["id"].as_str().filter(|s| !s.is_empty())?.to_string();
    if let Some(removed) = m.get("@removed") {
        let reason = removed["reason"].as_str().unwrap_or("deleted");
        let (change_kind, is_delete) = if reason.eq_ignore_ascii_case("changed") { ("moved", false) } else { ("removed", true) };
        if is_delete {
            gaps.push(CoverageGap::new("deletion_gap", format!("Outlook message {id} deleted in delta"), false));
        }
        return Some(ChangeV1 {
            object_id: id,
            revision: format!("removed:{reason}"),
            change_kind: change_kind.into(),
            thread_id: m["conversationId"].as_str().map(String::from),
            internet_message_id: m["internetMessageId"].as_str().map(String::from),
            in_reply_to: None,
            references: vec![],
            direction: "unknown".into(),
            from: None,
            to: vec![],
            cc: vec![],
            reply_to: vec![],
            received_at: None,
            timing_precision: "unknown".into(),
            folder_or_labels: vec![],
            subject: None,
            snippet: None,
            is_draft: false,
        });
    }

    let is_draft = m["isDraft"].as_bool().unwrap_or(false);
    let from = m["from"]["emailAddress"]["address"].as_str().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let direction = if is_draft {
        "draft"
    } else if from.as_deref().is_some_and(|f| self_addrs.contains(f)) {
        "outbound"
    } else if from.is_some() {
        "inbound"
    } else {
        "unknown"
    };

    let revision = m["changeKey"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| m["lastModifiedDateTime"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| m["receivedDateTime"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("v0")
        .to_string();

    let received_at = m["receivedDateTime"].as_str().filter(|s| !s.is_empty()).map(String::from);
    let timing_precision = if received_at.is_some() { "second" } else { "unknown" };
    let folder = m["parentFolderId"].as_str().filter(|s| !s.is_empty()).map(String::from);
    let references: Vec<String> = header_val(m, "References").map(|r| r.split_whitespace().map(String::from).collect()).unwrap_or_default();

    Some(ChangeV1 {
        object_id: id,
        revision,
        change_kind: "updated".into(),
        thread_id: m["conversationId"].as_str().map(String::from),
        internet_message_id: m["internetMessageId"].as_str().map(String::from).or_else(|| header_val(m, "Message-ID")),
        in_reply_to: header_val(m, "In-Reply-To"),
        references,
        direction: direction.into(),
        from,
        to: addresses(&m["toRecipients"]),
        cc: addresses(&m["ccRecipients"]),
        reply_to: addresses(&m["replyTo"]),
        received_at,
        timing_precision: timing_precision.into(),
        folder_or_labels: folder.into_iter().collect(),
        subject: m["subject"].as_str().map(String::from),
        snippet: m["bodyPreview"].as_str().map(String::from),
        is_draft,
    })
}

/// Core `graph_messages_delta_v1` sync engine, testable directly against a mock [`GraphGet`].
pub(crate) fn observe_with(req: &ObserveV1, get: &mut GraphGet) -> Result<ObservationPageV1, Failure> {
    if req.adapter_kind != ADAPTER_GRAPH_MESSAGES_DELTA_V1 {
        return Err(Failure::NotDone(format!("unsupported adapter_kind {:?}", req.adapter_kind)));
    }
    let observed_start = now_iso_ms();
    let mut gaps: Vec<CoverageGap> = Vec::new();
    let self_addrs = fetch_self_addresses(get);
    let initial_path = initial_delta_path(&req.resource_selector);

    let mut current_path = match (&req.page_ref, &req.expected_checkpoint) {
        (Some(p), _) => match validate_graph_link(p) {
            Ok(valid) => valid,
            Err(why) => {
                gaps.push(CoverageGap::new("foreign_link", why, false));
                return Ok(ObservationPageV1 {
                    feed_ref: req.feed_ref.clone(),
                    adapter_kind: ADAPTER_GRAPH_MESSAGES_DELTA_V1.into(),
                    observed_start,
                    observed_finish: now_iso_ms(),
                    changes: vec![],
                    continuation_ref: None,
                    terminal_cursor_ref: None,
                    gaps,
                    complete: false,
                    completeness_basis: "incomplete".into(),
                    provider_sequence: None,
                });
            }
        },
        (None, Some(cp)) if req.mode != "seed" => match validate_graph_link(cp) {
            Ok(valid) => valid,
            Err(why) => {
                gaps.push(CoverageGap::new("foreign_link", why, false));
                return Ok(ObservationPageV1 {
                    feed_ref: req.feed_ref.clone(),
                    adapter_kind: ADAPTER_GRAPH_MESSAGES_DELTA_V1.into(),
                    observed_start,
                    observed_finish: now_iso_ms(),
                    changes: vec![],
                    continuation_ref: None,
                    terminal_cursor_ref: None,
                    gaps,
                    complete: false,
                    completeness_basis: "incomplete".into(),
                    provider_sequence: None,
                });
            }
        },
        _ => initial_path.clone(),
    };

    // Keep latest change per (object_id, revision) while handling repeated/out-of-order updates.
    let mut changes_by_key: BTreeMap<(String, String), ChangeV1> = BTreeMap::new();
    let mut terminal_delta_link: Option<String> = None;
    let mut pending_next_link: Option<String> = None;
    let mut resynced_once = false;
    let mut complete = false;

    let mut pages = 0;
    while pages < MAX_DELTA_PAGES {
        pages += 1;
        let reply = get(&current_path, &[PREFER_IMMUTABLE_ID])?;
        if is_token_reset_error(&reply) && !resynced_once {
            resynced_once = true;
            gaps.push(CoverageGap::new("history_lost", "Graph delta token invalid or expired; performed full resync", false));
            changes_by_key.clear();
            current_path = initial_path.clone();
            continue;
        }
        if reply.status == 429 || reply.status == 503 {
            let detail = match reply.retry_after {
                Some(ref s) => format!("Graph throttling/lag (HTTP {}, retry-after {s}s)", reply.status),
                None => format!("Graph throttling/lag (HTTP {})", reply.status),
            };
            gaps.push(CoverageGap::new("provider_lag", detail, true));
            break;
        }
        if reply.status >= 400 {
            return Err(Failure::NotDone(format!("Microsoft Graph delta failed (HTTP {})", reply.status)));
        }

        if let Some(items) = reply.json["value"].as_array() {
            for item in items {
                match normalize_item(item, &self_addrs, &mut gaps) {
                    Some(ch) => {
                        changes_by_key.insert((ch.object_id.clone(), ch.revision.clone()), ch);
                    }
                    None => {
                        gaps.push(CoverageGap::new("unparsed_item", "Graph delta item lacked immutable id", false));
                    }
                }
            }
        }

        if let Some(next_link) = reply.json["@odata.nextLink"].as_str().filter(|s| !s.is_empty()) {
            match validate_graph_link(next_link) {
                Ok(valid_next) => {
                    if pages >= MAX_DELTA_PAGES {
                        pending_next_link = Some(format!("{GRAPH_ORIGIN}{valid_next}"));
                        break;
                    }
                    current_path = valid_next;
                    continue;
                }
                Err(why) => {
                    // Reject foreign link immediately with ZERO wrong-origin requests!
                    gaps.push(CoverageGap::new("foreign_link", why, false));
                    complete = false;
                    terminal_delta_link = None;
                    break;
                }
            }
        }

        if let Some(delta_link) = reply.json["@odata.deltaLink"].as_str().filter(|s| !s.is_empty()) {
            match validate_graph_link(delta_link) {
                Ok(valid_delta) => {
                    terminal_delta_link = Some(format!("{GRAPH_ORIGIN}{valid_delta}"));
                    complete = true;
                }
                Err(why) => {
                    gaps.push(CoverageGap::new("foreign_link", why, false));
                    complete = false;
                    terminal_delta_link = None;
                }
            }
        } else {
            gaps.push(CoverageGap::new("incomplete_range", "Graph delta response contained neither nextLink nor deltaLink", true));
        }
        break;
    }

    if pages >= MAX_DELTA_PAGES && !complete && pending_next_link.is_none() && !gaps.iter().any(|g| g.kind == "foreign_link" || g.kind == "provider_lag") {
        gaps.push(CoverageGap::new("incomplete_range", "Graph delta pagination reached page cap", true));
    }

    let observed_finish = now_iso_ms();
    // Revision 2 §1.2 / §2.0 / S16: Graph delta is eventual synchronization;
    // complete deltas alone NEVER certify strict negative absence.
    let completeness_basis = if complete && gaps.is_empty() { "eventual_delta" } else { "incomplete" };

    Ok(ObservationPageV1 {
        feed_ref: req.feed_ref.clone(),
        adapter_kind: ADAPTER_GRAPH_MESSAGES_DELTA_V1.into(),
        observed_start,
        observed_finish,
        changes: changes_by_key.into_values().collect(),
        continuation_ref: pending_next_link,
        terminal_cursor_ref: terminal_delta_link,
        gaps,
        complete,
        completeness_basis: completeness_basis.into(),
        provider_sequence: None,
    })
}

#[cfg(test)]
#[path = "outlook_observe_tests.rs"]
mod tests;
