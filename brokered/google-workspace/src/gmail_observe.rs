//! Native Gmail observation adapter (`gmail_history_v1`, Revision 2 §2.0, S15).
//!
//! Invoked strictly via internal `io.magnus/observe` (never listed in
//! `tools/list` or callable via `tools/call`).
//!
//! Guarantees:
//! - Captures the mailbox `historyId` anchor via `/profile` BEFORE initial
//!   enumeration so messages arriving during seeding are captured by the
//!   subsequent `history.list` catch-up replay.
//! - Paginates all `messages.list` pages for the approved scope (no 50-thread cap).
//! - Hydrates affected messages once per `(id, historyId)` with thread, labels,
//!   `internalDate`, `From`, `To`, `Cc`, `Reply-To`, `Subject`, `Message-ID`,
//!   `In-Reply-To`, and `References`.
//! - Resolves self aliases (`/profile` + `/settings/sendAs`) to distinguish
//!   `inbound`, `outbound`, and `draft` messages accurately.
//! - Flags imported-message timing ambiguity (`ambiguous_import` + gap).
//! - Handles expired `startHistoryId` (HTTP 404) via full resync + explicit
//!   `history_lost` gap, and deleted messages via `removed` change + `deletion_gap`.

use crate::gmail::{enc, explain, read_body, HOST};
use magnus_brokered_kit::observe::{ChangeV1, CoverageGap, ObservationPageV1, ObserveV1, ADAPTER_GMAIL_HISTORY_V1};
use magnus_brokered_kit::{exchange, https, Failure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum `messages.list` pages enumerated during one seed/resync round.
const MAX_SEED_PAGES: usize = 64;
/// Maximum `history.list` pages replayed during one sync round.
const MAX_HISTORY_PAGES: usize = 64;
/// Maximum `messages.list` page size allowed by Gmail REST API.
const LIST_PAGE_SIZE: usize = 500;
/// Skew threshold (seconds) between RFC 5322 `Date` header and Gmail `internalDate`
/// beyond which timing is flagged as `ambiguous_import`.
const IMPORT_SKEW_THRESHOLD_SECS: i64 = 3600;

/// Raw HTTP response (status + parsed JSON body) from Gmail REST API.
pub(crate) struct GmailReply {
    pub(crate) status: u16,
    pub(crate) json: Value,
}

/// Abstract Gmail GET transport so S15 tests run deterministically without network I/O.
pub(crate) type GmailGet<'a> = dyn FnMut(&str) -> Result<GmailReply, Failure> + 'a;

fn now_iso_ms() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    epoch_ms_to_rfc3339(ms)
}

/// Convert Unix epoch milliseconds to RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub(crate) fn epoch_ms_to_rfc3339(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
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

/// Parse an RFC 2822 / RFC 5322 `Date` header into Unix epoch seconds (best-effort)
/// for detecting large skew against Gmail's `internalDate`.
fn parse_rfc5322_date_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let without_dow = match s.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => s,
    };
    let parts: Vec<&str> = without_dow.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let tz_offset_secs = parts.get(4).map(|tz| parse_tz_offset(tz)).unwrap_or(0);

    // Days since 1970-01-01 (Howard Hinnant inverse).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs)
}

fn parse_tz_offset(tz: &str) -> i64 {
    if tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("GMT") || tz == "Z" {
        return 0;
    }
    if tz.len() == 5 && (tz.starts_with('+') || tz.starts_with('-')) {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        if let (Ok(h), Ok(m)) = (tz[1..3].parse::<i64>(), tz[3..5].parse::<i64>()) {
            return sign * (h * 3600 + m * 60);
        }
    }
    0
}

fn live_gmail_get(path: &str, token: &str) -> Result<GmailReply, Failure> {
    let s = https(&format!("{HOST}:443")).map_err(|e| Failure::NotDone(format!("{e}. Nothing was changed.")))?;
    let r = exchange(s, "GET", HOST, &format!("/gmail/v1/users/me{path}"), token, None).map_err(Failure::NotDone)?;
    if r.status == 404 {
        return Ok(GmailReply { status: 404, json: Value::Null });
    }
    if r.status >= 400 {
        return Err(explain(&r, false));
    }
    let json = read_body(&r.body, false)?;
    Ok(GmailReply { status: r.status, json })
}

/// Entry point registered with `magnus_brokered_kit::serve_with_observer`.
pub(crate) fn observe(req_val: &Value, token: &str) -> Result<Value, Failure> {
    let req = ObserveV1::from_value(req_val).map_err(Failure::NotDone)?;
    let page = observe_with(&req, &mut |path| live_gmail_get(path, token))?;
    Ok(page.to_value())
}

fn extract_email_addr(raw: &str) -> Option<String> {
    let s = raw.trim();
    let candidate = match (s.find('<'), s.rfind('>')) {
        (Some(a), Some(b)) if a < b => s[a + 1..b].trim(),
        _ => s,
    };
    let lower = candidate.to_ascii_lowercase();
    lower.contains('@').then_some(lower)
}

fn split_addresses(raw: &str) -> Vec<String> {
    raw.split(',').filter_map(extract_email_addr).collect()
}

fn header_val(m: &Value, name: &str) -> Option<String> {
    m["payload"]["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .and_then(|h| h["value"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn selector_labels(selector: &Value) -> Vec<String> {
    let from_arr: Vec<String> = selector["label_ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
    if !from_arr.is_empty() {
        return from_arr;
    }
    if let Some(one) = selector["label_id"].as_str().filter(|s| !s.is_empty()) {
        return vec![one.to_string()];
    }
    vec!["INBOX".to_string()]
}

fn fetch_profile_and_aliases(get: &mut GmailGet) -> Result<(String, BTreeSet<String>), Failure> {
    let prof = get("/profile")?;
    if prof.status >= 400 {
        return Err(Failure::NotDone(format!("Gmail profile lookup failed (HTTP {})", prof.status)));
    }
    let history_id = prof.json["historyId"]
        .as_str()
        .map(String::from)
        .or_else(|| prof.json["historyId"].as_u64().map(|n| n.to_string()))
        .ok_or_else(|| Failure::NotDone("Gmail profile returned no historyId".into()))?;
    let mut aliases = BTreeSet::new();
    if let Some(email) = prof.json["emailAddress"].as_str().and_then(extract_email_addr) {
        aliases.insert(email);
    }
    // Best-effort sendAs alias resolution; falls back cleanly if scope omits gmail.settings.basic.
    if let Ok(resp) = get("/settings/sendAs") {
        if resp.status < 400 {
            for entry in resp.json["sendAs"].as_array().into_iter().flatten() {
                let verified = entry["verificationStatus"].as_str().is_none_or(|st| st.eq_ignore_ascii_case("accepted") || st.is_empty());
                let is_primary = entry["isPrimary"].as_bool().unwrap_or(false);
                if verified || is_primary {
                    if let Some(addr) = entry["sendAsEmail"].as_str().and_then(extract_email_addr) {
                        aliases.insert(addr);
                    }
                }
            }
        }
    }
    Ok((history_id, aliases))
}

enum GmailResume {
    Seed { anchor_hid: String, page_token: String },
    History { start_hid: String, page_token: String },
}

impl GmailResume {
    fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.splitn(3, ':');
        let kind = parts.next()?;
        let id = parts.next().filter(|s| !s.is_empty())?;
        let tok = parts.next().filter(|s| !s.is_empty())?;
        match kind {
            "seed" => Some(Self::Seed { anchor_hid: id.to_string(), page_token: tok.to_string() }),
            "history" => Some(Self::History { start_hid: id.to_string(), page_token: tok.to_string() }),
            _ => None,
        }
    }

    fn seed(anchor_hid: &str, page_token: &str) -> String {
        format!("seed:{anchor_hid}:{page_token}")
    }

    fn history(start_hid: &str, page_token: &str) -> String {
        format!("history:{start_hid}:{page_token}")
    }
}

fn enumerate_seed_ids(labels: &[String], start_page_token: Option<&str>, get: &mut GmailGet) -> Result<(Vec<String>, Option<String>), Failure> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut page_token: Option<String> = start_page_token.map(String::from);
    let label_qs: String = labels.iter().map(|l| format!("&labelIds={}", enc(l))).collect();

    for _ in 0..MAX_SEED_PAGES {
        let mut path = format!("/messages?maxResults={LIST_PAGE_SIZE}{label_qs}");
        if let Some(ref tok) = page_token {
            path.push_str(&format!("&pageToken={}", enc(tok)));
        }
        let resp = get(&path)?;
        if resp.status >= 400 {
            return Err(Failure::NotDone(format!("Gmail messages.list failed (HTTP {})", resp.status)));
        }
        for m in resp.json["messages"].as_array().into_iter().flatten() {
            if let Some(id) = m["id"].as_str().filter(|s| !s.is_empty()) {
                if seen.insert(id.to_string()) {
                    ids.push(id.to_string());
                }
            }
        }
        page_token = resp.json["nextPageToken"].as_str().filter(|s| !s.is_empty()).map(String::from);
        if page_token.is_none() {
            return Ok((ids, None));
        }
    }
    Ok((ids, page_token))
}

enum HistoryOutcome {
    Ok { terminal_history_id: String, touched_ids: Vec<String>, deleted_ids: Vec<String>, next_page_token: Option<String> },
    ExpiredHistoryId,
}

fn replay_history(start_history_id: &str, labels: &[String], start_page_token: Option<&str>, get: &mut GmailGet) -> Result<HistoryOutcome, Failure> {
    let mut touched = Vec::new();
    let mut touched_set = BTreeSet::new();
    let mut deleted = Vec::new();
    let mut deleted_set = BTreeSet::new();
    let mut terminal = start_history_id.to_string();
    let mut page_token: Option<String> = start_page_token.map(String::from);
    let label_filter = if labels.len() == 1 { format!("&labelId={}", enc(&labels[0])) } else { String::new() };

    for _ in 0..MAX_HISTORY_PAGES {
        let mut path = format!("/history?startHistoryId={}&maxResults=500{label_filter}", enc(start_history_id));
        if let Some(ref tok) = page_token {
            path.push_str(&format!("&pageToken={}", enc(tok)));
        }
        let resp = get(&path)?;
        if resp.status == 404 {
            return Ok(HistoryOutcome::ExpiredHistoryId);
        }
        if resp.status >= 400 {
            return Err(Failure::NotDone(format!("Gmail history.list failed (HTTP {})", resp.status)));
        }
        if let Some(hid) = resp.json["historyId"].as_str().map(String::from).or_else(|| resp.json["historyId"].as_u64().map(|n| n.to_string())) {
            terminal = hid;
        }
        for rec in resp.json["history"].as_array().into_iter().flatten() {
            for key in ["messagesAdded", "labelsAdded", "labelsRemoved"] {
                for item in rec[key].as_array().into_iter().flatten() {
                    if let Some(id) = item["message"]["id"].as_str().filter(|s| !s.is_empty()) {
                        if touched_set.insert(id.to_string()) {
                            touched.push(id.to_string());
                        }
                    }
                }
            }
            for item in rec["messagesDeleted"].as_array().into_iter().flatten() {
                if let Some(id) = item["message"]["id"].as_str().filter(|s| !s.is_empty()) {
                    if deleted_set.insert(id.to_string()) {
                        deleted.push(id.to_string());
                    }
                }
            }
        }
        page_token = resp.json["nextPageToken"].as_str().filter(|s| !s.is_empty()).map(String::from);
        if page_token.is_none() {
            return Ok(HistoryOutcome::Ok { terminal_history_id: terminal, touched_ids: touched, deleted_ids: deleted, next_page_token: None });
        }
    }
    Ok(HistoryOutcome::Ok { terminal_history_id: terminal, touched_ids: touched, deleted_ids: deleted, next_page_token: page_token })
}

fn hydrate_message(id: &str, fallback_rev: &str, aliases: &BTreeSet<String>, get: &mut GmailGet, gaps: &mut Vec<CoverageGap>) -> Result<ChangeV1, Failure> {
    let path = format!(
        "/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=To&metadataHeaders=Cc&metadataHeaders=Reply-To&metadataHeaders=Subject&metadataHeaders=Date&metadataHeaders=Message-ID&metadataHeaders=In-Reply-To&metadataHeaders=References&metadataHeaders=Received&metadataHeaders=X-Gmail-Import",
        enc(id)
    );
    let resp = get(&path)?;
    if resp.status == 404 {
        gaps.push(CoverageGap::new("deletion_gap", format!("message {id} vanished before hydration"), false));
        return Ok(ChangeV1 {
            object_id: id.to_string(),
            revision: fallback_rev.to_string(),
            change_kind: "removed".into(),
            thread_id: None,
            internet_message_id: None,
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
    if resp.status >= 400 {
        return Err(Failure::NotDone(format!("Gmail message hydration failed for {id} (HTTP {})", resp.status)));
    }
    let m = &resp.json;
    let labels: Vec<String> = m["labelIds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
    let is_draft = labels.iter().any(|l| l == "DRAFT");
    let from_raw = header_val(m, "From");
    let from_addr = from_raw.as_deref().and_then(extract_email_addr);
    let is_self_from = from_addr.as_deref().is_some_and(|a| aliases.contains(a));
    let in_sent = labels.iter().any(|l| l == "SENT");
    let in_inbox = labels.iter().any(|l| l == "INBOX");
    let direction = if is_draft {
        "draft"
    } else if is_self_from || (in_sent && !in_inbox) {
        "outbound"
    } else if from_addr.is_some() {
        "inbound"
    } else {
        "unknown"
    };

    let internal_ms = m["internalDate"].as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| m["internalDate"].as_i64());
    let date_hdr = header_val(m, "Date");
    let has_import_hdr = header_val(m, "X-Gmail-Import").is_some() || m["imported"].as_bool().unwrap_or(false);
    let (received_at, timing_precision) = match internal_ms {
        Some(ms) => {
            let iso = epoch_ms_to_rfc3339(ms);
            let date_skew = date_hdr.as_deref().and_then(parse_rfc5322_date_secs).is_some_and(|dsecs| (ms.div_euclid(1000) - dsecs).abs() > IMPORT_SKEW_THRESHOLD_SECS);
            if has_import_hdr || date_skew {
                gaps.push(CoverageGap::new("import_ambiguity", format!("message {id} has imported or skewed timing"), false));
                (Some(iso), "ambiguous_import")
            } else {
                (Some(iso), "millisecond")
            }
        }
        None => {
            gaps.push(CoverageGap::new("unparsed_item", format!("message {id} missing internalDate"), false));
            (None, "unknown")
        }
    };

    let revision = m["historyId"].as_str().map(String::from).or_else(|| m["historyId"].as_u64().map(|n| n.to_string())).unwrap_or_else(|| fallback_rev.to_string());
    let references: Vec<String> = header_val(m, "References").map(|r| r.split_whitespace().map(String::from).collect()).unwrap_or_default();

    Ok(ChangeV1 {
        object_id: id.to_string(),
        revision,
        change_kind: "created".into(),
        thread_id: m["threadId"].as_str().map(String::from),
        internet_message_id: header_val(m, "Message-ID"),
        in_reply_to: header_val(m, "In-Reply-To"),
        references,
        direction: direction.into(),
        from: from_addr.or(from_raw),
        to: header_val(m, "To").map(|v| split_addresses(&v)).unwrap_or_default(),
        cc: header_val(m, "Cc").map(|v| split_addresses(&v)).unwrap_or_default(),
        reply_to: header_val(m, "Reply-To").map(|v| split_addresses(&v)).unwrap_or_default(),
        received_at,
        timing_precision: timing_precision.into(),
        folder_or_labels: labels,
        subject: header_val(m, "Subject"),
        snippet: m["snippet"].as_str().map(String::from),
        is_draft,
    })
}

/// Core `gmail_history_v1` sync engine, testable directly against a mock [`GmailGet`].
pub(crate) fn observe_with(req: &ObserveV1, get: &mut GmailGet) -> Result<ObservationPageV1, Failure> {
    if req.adapter_kind != ADAPTER_GMAIL_HISTORY_V1 {
        return Err(Failure::NotDone(format!("unsupported adapter_kind {:?}", req.adapter_kind)));
    }
    let observed_start = now_iso_ms();
    let labels = selector_labels(&req.resource_selector);
    let mut gaps: Vec<CoverageGap> = Vec::new();
    let resume = match req.page_ref.as_deref() {
        Some(raw) => match GmailResume::parse(raw) {
            Some(parsed) => Some(parsed),
            None => {
                gaps.push(CoverageGap::new("incomplete_range", "malformed Gmail continuation_ref", true));
                return Ok(ObservationPageV1 {
                    feed_ref: req.feed_ref.clone(),
                    adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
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
        None => None,
    };

    let (anchor_history_id, aliases) = fetch_profile_and_aliases(get)?;

    let mut need_full_seed = false;
    let mut terminal_history_id = anchor_history_id.clone();
    let mut touched_ids: Vec<String> = Vec::new();
    let mut deleted_ids: Vec<String> = Vec::new();
    let mut continuation_ref: Option<String> = None;

    match resume {
        Some(GmailResume::Seed { anchor_hid, page_token }) => {
            terminal_history_id = anchor_hid.clone();
            let (seeded, next_tok) = enumerate_seed_ids(&labels, Some(&page_token), get)?;
            touched_ids.extend(seeded);
            if let Some(tok) = next_tok {
                continuation_ref = Some(GmailResume::seed(&anchor_hid, &tok));
            } else {
                match replay_history(&anchor_hid, &labels, None, get)? {
                    HistoryOutcome::Ok { terminal_history_id: th, touched_ids: catchup, deleted_ids: catchup_del, next_page_token } => {
                        terminal_history_id = th;
                        touched_ids.extend(catchup);
                        deleted_ids.extend(catchup_del);
                        if let Some(ctok) = next_page_token {
                            continuation_ref = Some(GmailResume::history(&anchor_hid, &ctok));
                        }
                    }
                    HistoryOutcome::ExpiredHistoryId => {
                        gaps.push(CoverageGap::new("history_lost", "Gmail anchor historyId expired during seed catch-up", false));
                    }
                }
            }
        }
        Some(GmailResume::History { start_hid, page_token }) => match replay_history(&start_hid, &labels, Some(&page_token), get)? {
            HistoryOutcome::Ok { terminal_history_id: th, touched_ids: t, deleted_ids: d, next_page_token } => {
                terminal_history_id = th;
                touched_ids = t;
                deleted_ids = d;
                if let Some(tok) = next_page_token {
                    continuation_ref = Some(GmailResume::history(&start_hid, &tok));
                }
            }
            HistoryOutcome::ExpiredHistoryId => {
                gaps.push(CoverageGap::new("history_lost", format!("Gmail startHistoryId {start_hid} expired during continuation; performed full resync"), false));
                need_full_seed = true;
            }
        },
        None => {
            need_full_seed = req.expected_checkpoint.is_none() || req.mode == "seed";
            if !need_full_seed {
                if let Some(ref start_hid) = req.expected_checkpoint {
                    match replay_history(start_hid, &labels, None, get)? {
                        HistoryOutcome::Ok { terminal_history_id: th, touched_ids: t, deleted_ids: d, next_page_token } => {
                            terminal_history_id = th;
                            touched_ids = t;
                            deleted_ids = d;
                            if let Some(tok) = next_page_token {
                                continuation_ref = Some(GmailResume::history(start_hid, &tok));
                            }
                        }
                        HistoryOutcome::ExpiredHistoryId => {
                            gaps.push(CoverageGap::new("history_lost", format!("Gmail startHistoryId {start_hid} expired; performed full resync"), false));
                            need_full_seed = true;
                        }
                    }
                }
            }
        }
    }

    if need_full_seed {
        // Anchor was captured via `/profile` BEFORE enumeration; enumerate pages then replay from anchor once complete.
        let (seeded, next_tok) = enumerate_seed_ids(&labels, None, get)?;
        touched_ids.extend(seeded);
        if let Some(tok) = next_tok {
            continuation_ref = Some(GmailResume::seed(&anchor_history_id, &tok));
        } else {
            match replay_history(&anchor_history_id, &labels, None, get)? {
                HistoryOutcome::Ok { terminal_history_id: th, touched_ids: catchup, deleted_ids: catchup_del, next_page_token } => {
                    terminal_history_id = th;
                    touched_ids.extend(catchup);
                    deleted_ids.extend(catchup_del);
                    if let Some(ctok) = next_page_token {
                        continuation_ref = Some(GmailResume::history(&anchor_history_id, &ctok));
                    }
                }
                HistoryOutcome::ExpiredHistoryId => {
                    gaps.push(CoverageGap::new("history_lost", "Gmail anchor historyId expired during seed catch-up", false));
                }
            }
        }
    }

    // Deduplicate touched and deleted IDs while preserving stable order.
    let mut deleted_set: BTreeSet<String> = BTreeSet::new();
    for id in deleted_ids {
        deleted_set.insert(id);
    }
    if !deleted_set.is_empty() {
        gaps.push(CoverageGap::new("deletion_gap", format!("{} message(s) deleted in Gmail history", deleted_set.len()), false));
    }

    let mut by_id: BTreeMap<String, ChangeV1> = BTreeMap::new();
    let mut unique_touched = BTreeSet::new();
    for id in touched_ids {
        if deleted_set.contains(&id) || !unique_touched.insert(id.clone()) {
            continue;
        }
        let ch = hydrate_message(&id, &terminal_history_id, &aliases, get, &mut gaps)?;
        by_id.insert(format!("{}:{}", ch.object_id, ch.revision), ch);
    }
    for id in deleted_set {
        let ch = ChangeV1 {
            object_id: id.clone(),
            revision: terminal_history_id.clone(),
            change_kind: "removed".into(),
            thread_id: None,
            internet_message_id: None,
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
        };
        by_id.insert(format!("{}:{}", ch.object_id, ch.revision), ch);
    }

    let observed_finish = now_iso_ms();
    let complete = continuation_ref.is_none() && !gaps.iter().any(|g| g.kind == "incomplete_range");
    let completeness_basis = if complete && gaps.is_empty() { "history_replay_complete" } else { "incomplete" };

    Ok(ObservationPageV1 {
        feed_ref: req.feed_ref.clone(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        observed_start,
        observed_finish,
        changes: by_id.into_values().collect(),
        continuation_ref,
        terminal_cursor_ref: complete.then_some(terminal_history_id.clone()),
        gaps,
        complete,
        completeness_basis: completeness_basis.into(),
        provider_sequence: Some(terminal_history_id),
    })
}

#[cfg(test)]
#[path = "gmail_observe_tests.rs"]
mod tests;
