//! S15 — Native Gmail observation adapter (`gmail_history_v1`) tests:
//! - Reply beyond 50 threads (full pagination)
//! - Same snippet across two different replies / messages
//! - New message arriving during seed enumeration (caught by anchor history replay)
//! - Self alias resolved via `/settings/sendAs` classified as `outbound`, not `inbound`
//! - Expired `startHistoryId` (HTTP 404) triggers full resync + explicit `history_lost` gap
//! - Imported message timing skew flagged as `ambiguous_import` + `import_ambiguity` gap
//! - Deleted message / 404 on hydration emits `removed` + explicit `deletion_gap`
//! - `io.magnus/observe` never appears in `tools/list` or `tools/call`

use super::*;
use magnus_brokered_kit::observe::{ObserveV1, ADAPTER_GMAIL_HISTORY_V1, OBSERVE_METHOD, PROTOCOL_V1};
use serde_json::json;

fn req(mode: &str, checkpoint: Option<&str>) -> ObserveV1 {
    ObserveV1 {
        protocol_version: PROTOCOL_V1.into(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        mode: mode.into(),
        source_id: "gmail_inbox".into(),
        feed_ref: "feed_gmail_1".into(),
        connection_generation: 1,
        definition_revision: "def_1".into(),
        resource_selector: json!({ "label_ids": ["INBOX"] }),
        expected_checkpoint: checkpoint.map(String::from),
        page_ref: None,
        target_interval: None,
        verification_ref: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn msg_json(id: &str, thread: &str, hid: &str, from: &str, snippet: &str, labels: &[&str], internal_ms: i64, date_hdr: &str) -> Value {
    json!({
        "id": id,
        "threadId": thread,
        "historyId": hid,
        "labelIds": labels,
        "snippet": snippet,
        "internalDate": internal_ms.to_string(),
        "payload": {
            "headers": [
                { "name": "From", "value": from },
                { "name": "To", "value": "mo@company.com" },
                { "name": "Subject", "value": "Re: Contract" },
                { "name": "Date", "value": date_hdr },
                { "name": "Message-ID", "value": format!("<{id}@mail.example>") },
                { "name": "In-Reply-To", "value": "<root@mail.example>" },
                { "name": "References", "value": "<root@mail.example>" }
            ]
        }
    })
}

/// S15a: Reply beyond 50 threads, same snippet, and new message arriving during seed.
#[test]
fn s15_reply_beyond_50_threads_same_snippet_and_message_during_seed() {
    // 2026-12-24T12:00:00Z = 1798113600000 ms
    let ts_ms: i64 = 1_798_113_600_000;
    let date_ok = "Thu, 24 Dec 2026 12:00:00 +0000";

    // Page 1 has 50 messages (m1..m50); Page 2 has m51 & m52 (same snippet "Sounds good!").
    // During seed, m_during arrives at historyId 105 (caught by anchor replay from 100!).
    let p1: Vec<Value> = (1..=50).map(|i| json!({ "id": format!("m{i}") })).collect();
    let p2: Vec<Value> = vec![json!({ "id": "m51" }), json!({ "id": "m52" })];

    let page = observe_with(&req("seed", None), &mut |path| {
        if path == "/profile" {
            return Ok(GmailReply { status: 200, json: json!({ "emailAddress": "mo@company.com", "historyId": "100" }) });
        }
        if path == "/settings/sendAs" {
            return Ok(GmailReply { status: 200, json: json!({ "sendAs": [{ "sendAsEmail": "mo@company.com", "isPrimary": true }] }) });
        }
        if path.starts_with("/messages?") && !path.contains("pageToken=") {
            return Ok(GmailReply { status: 200, json: json!({ "messages": p1, "nextPageToken": "pg2" }) });
        }
        if path.contains("pageToken=pg2") {
            return Ok(GmailReply { status: 200, json: json!({ "messages": p2 }) });
        }
        if path.starts_with("/history?startHistoryId=100") {
            return Ok(GmailReply {
                status: 200,
                json: json!({
                    "historyId": "105",
                    "history": [{ "messagesAdded": [{ "message": { "id": "m_during" } }] }]
                }),
            });
        }
        if let Some(rest) = path.strip_prefix("/messages/") {
            let id = rest.split('?').next().unwrap();
            let hid = if id == "m_during" { "105" } else { "100" };
            return Ok(GmailReply { status: 200, json: msg_json(id, &format!("t_{id}"), hid, "client@vendor.com", "Sounds good!", &["INBOX"], ts_ms, date_ok) });
        }
        panic!("unexpected path: {path}");
    })
    .unwrap();

    assert!(page.complete);
    assert!(page.gaps.is_empty());
    assert_eq!(page.terminal_cursor_ref.as_deref(), Some("105"));
    assert_eq!(page.changes.len(), 53, "must hydrate all 52 paginated messages + 1 catch-up message");
    assert!(page.changes.iter().any(|c| c.object_id == "m51" && c.direction == "inbound"));
    assert!(page.changes.iter().any(|c| c.object_id == "m52" && c.direction == "inbound"));
    assert!(page.changes.iter().any(|c| c.object_id == "m_during" && c.revision == "105"));
}

/// S15b: Self alias from sendAs is classified as outbound (not inbound), drafts as draft.
#[test]
fn s15_self_alias_and_draft_direction_classification() {
    let ts_ms: i64 = 1_798_113_600_000;
    let date_ok = "Thu, 24 Dec 2026 12:00:00 +0000";

    let page = observe_with(&req("incremental", Some("200")), &mut |path| {
        if path == "/profile" {
            return Ok(GmailReply { status: 200, json: json!({ "emailAddress": "mo@company.com", "historyId": "205" }) });
        }
        if path == "/settings/sendAs" {
            return Ok(GmailReply {
                status: 200,
                json: json!({
                    "sendAs": [
                        { "sendAsEmail": "mo@company.com", "isPrimary": true },
                        { "sendAsEmail": "ceo@alias.company.com", "verificationStatus": "accepted" }
                    ]
                }),
            });
        }
        if path.starts_with("/history?startHistoryId=200") {
            return Ok(GmailReply {
                status: 200,
                json: json!({
                    "historyId": "205",
                    "history": [{
                        "messagesAdded": [
                            { "message": { "id": "m_alias_self" } },
                            { "message": { "id": "m_draft" } },
                            { "message": { "id": "m_external" } }
                        ]
                    }]
                }),
            });
        }
        if path.starts_with("/messages/m_alias_self") {
            return Ok(GmailReply {
                status: 200,
                json: msg_json("m_alias_self", "t1", "201", "Mo <CEO@Alias.Company.com>", "Sent from alias", &["INBOX", "SENT"], ts_ms, date_ok),
            });
        }
        if path.starts_with("/messages/m_draft") {
            return Ok(GmailReply { status: 200, json: msg_json("m_draft", "t1", "202", "mo@company.com", "Draft", &["DRAFT"], ts_ms, date_ok) });
        }
        if path.starts_with("/messages/m_external") {
            return Ok(GmailReply { status: 200, json: msg_json("m_external", "t1", "203", "Partner <p@partner.io>", "Reply", &["INBOX"], ts_ms, date_ok) });
        }
        panic!("unexpected path: {path}");
    })
    .unwrap();

    let find = |id: &str| page.changes.iter().find(|c| c.object_id == id).unwrap();
    assert_eq!(find("m_alias_self").direction, "outbound");
    assert_eq!(find("m_draft").direction, "draft");
    assert!(find("m_draft").is_draft);
    assert_eq!(find("m_external").direction, "inbound");
}

/// S15c: Expired historyId (404), imported message timing ambiguity, and deletion gap.
#[test]
fn s15_expired_history_import_ambiguity_and_deletion_gap() {
    let ts_ms: i64 = 1_798_113_600_000;
    // Skewed Date header 5 days earlier -> ambiguous_import!
    let skewed_date = "Sat, 19 Dec 2026 12:00:00 +0000";

    let page = observe_with(&req("incremental", Some("50")), &mut |path| {
        if path == "/profile" {
            return Ok(GmailReply { status: 200, json: json!({ "emailAddress": "mo@company.com", "historyId": "300" }) });
        }
        if path == "/settings/sendAs" {
            return Ok(GmailReply { status: 200, json: json!({ "sendAs": [] }) });
        }
        // Old historyId 50 expired -> 404 triggers full resync + history_lost gap.
        if path.starts_with("/history?startHistoryId=50") {
            return Ok(GmailReply { status: 404, json: Value::Null });
        }
        if path.starts_with("/messages?") {
            return Ok(GmailReply { status: 200, json: json!({ "messages": [{ "id": "m_imported" }, { "id": "m_vanished" }] }) });
        }
        if path.starts_with("/history?startHistoryId=300") {
            return Ok(GmailReply { status: 200, json: json!({ "historyId": "301", "history": [{ "messagesDeleted": [{ "message": { "id": "m_deleted" } }] }] }) });
        }
        if path.starts_with("/messages/m_imported") {
            return Ok(GmailReply { status: 200, json: msg_json("m_imported", "t9", "300", "old@vendor.com", "Imported", &["INBOX"], ts_ms, skewed_date) });
        }
        if path.starts_with("/messages/m_vanished") {
            return Ok(GmailReply { status: 404, json: Value::Null });
        }
        panic!("unexpected path: {path}");
    })
    .unwrap();

    let gap_kinds: Vec<&str> = page.gaps.iter().map(|g| g.kind.as_str()).collect();
    assert!(gap_kinds.contains(&"history_lost"), "expired historyId must record history_lost gap: {gap_kinds:?}");
    assert!(gap_kinds.contains(&"import_ambiguity"), "skewed imported message must record import_ambiguity gap: {gap_kinds:?}");
    assert!(gap_kinds.contains(&"deletion_gap"), "deleted/vanished message must record deletion_gap: {gap_kinds:?}");
    assert_eq!(page.completeness_basis, "incomplete");

    let imported = page.changes.iter().find(|c| c.object_id == "m_imported").unwrap();
    assert_eq!(imported.timing_precision, "ambiguous_import");
    let vanished = page.changes.iter().find(|c| c.object_id == "m_vanished").unwrap();
    assert_eq!(vanished.change_kind, "removed");
    let deleted = page.changes.iter().find(|c| c.object_id == "m_deleted").unwrap();
    assert_eq!(deleted.change_kind, "removed");
}

/// S15d: `io.magnus/observe` is strictly excluded from `tools/list` and `tools/call`.
#[test]
fn s15_observe_rpc_never_exposed_in_agent_tool_catalog() {
    let tools = crate::tools();
    let list_resp =
        magnus_brokered_kit::answer_with_observer(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }), "magnus-google-workspace", &tools, Some(observe))
            .unwrap();
    let names: Vec<&str> = list_resp["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(!names.iter().any(|n| n.contains("observe")), "observe must never appear in tools/list");

    let call_resp = magnus_brokered_kit::answer_with_observer(
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": OBSERVE_METHOD, "arguments": {}, "_meta": { "io.magnus/access-token": "t" } } }),
        "magnus-google-workspace",
        &tools,
        Some(observe),
    )
    .unwrap();
    assert_eq!(call_resp["result"]["isError"], true, "tools/call must reject observe");
}

/// R16: A 65-page Gmail sync resumes across slices via `continuation_ref`,
/// preserving every item on pages 1..=65 without advancing `terminal_cursor_ref`
/// until the final slice finishes.
#[test]
fn r16_gmail_65_page_resumable_sync() {
    let ts_ms: i64 = 1_798_113_600_000;
    let date_ok = "Thu, 24 Dec 2026 12:00:00 +0000";

    let mut mock_gmail = |path: &str| -> Result<GmailReply, Failure> {
        if path == "/profile" {
            return Ok(GmailReply { status: 200, json: json!({ "emailAddress": "mo@company.com", "historyId": "900" }) });
        }
        if path == "/settings/sendAs" {
            return Ok(GmailReply { status: 200, json: json!({ "sendAs": [{ "sendAsEmail": "mo@company.com", "isPrimary": true }] }) });
        }
        if path.starts_with("/messages?") {
            let page_num: usize = path.split("pageToken=p").nth(1).and_then(|s| s.split('&').next()).and_then(|s| s.parse().ok()).unwrap_or(1);
            let mut body = json!({ "messages": [{ "id": format!("seed_m_{page_num}") }] });
            if page_num < 65 {
                body["nextPageToken"] = json!(format!("p{}", page_num + 1));
            }
            return Ok(GmailReply { status: 200, json: body });
        }
        if path.starts_with("/history?startHistoryId=900") {
            return Ok(GmailReply {
                status: 200,
                json: json!({
                    "historyId": "905",
                    "history": [{ "messagesAdded": [{ "message": { "id": "catchup_m" } }] }]
                }),
            });
        }
        if path.starts_with("/history?startHistoryId=905") {
            let page_num: usize = path.split("pageToken=hp").nth(1).and_then(|s| s.split('&').next()).and_then(|s| s.parse().ok()).unwrap_or(1);
            let mut body = json!({
                "historyId": format!("{}", 905 + page_num),
                "history": [{ "messagesAdded": [{ "message": { "id": format!("hist_m_{page_num}") } }] }]
            });
            if page_num < 65 {
                body["nextPageToken"] = json!(format!("hp{}", page_num + 1));
            }
            return Ok(GmailReply { status: 200, json: body });
        }
        if let Some(rest) = path.strip_prefix("/messages/") {
            let id = rest.split('?').next().unwrap();
            return Ok(GmailReply { status: 200, json: msg_json(id, &format!("t_{id}"), "970", "client@vendor.com", "Update", &["INBOX"], ts_ms, date_ok) });
        }
        panic!("unexpected path: {path}");
    };

    // 1. 65-page seed: slice 1 yields 64 items + continuation_ref, complete=false, terminal_cursor_ref=None.
    let slice1 = observe_with(&req("seed", None), &mut mock_gmail).unwrap();
    assert!(!slice1.complete);
    assert!(slice1.terminal_cursor_ref.is_none(), "terminal cursor must not advance on partial slice");
    assert!(slice1.gaps.is_empty(), "clean resumable slice must not record permanent gap");
    assert_eq!(slice1.changes.len(), 64);
    let cont1 = slice1.continuation_ref.clone().expect("slice 1 must return continuation_ref");

    // Slice 2 resumes from continuation_ref, yields page 65 + anchor catch-up, complete=true, terminal_cursor_ref=905.
    let mut r2 = req("seed", None);
    r2.page_ref = Some(cont1);
    let slice2 = observe_with(&r2, &mut mock_gmail).unwrap();
    assert!(slice2.complete);
    assert!(slice2.continuation_ref.is_none());
    assert!(slice2.gaps.is_empty());
    assert_eq!(slice2.terminal_cursor_ref.as_deref(), Some("905"));
    assert!(slice2.changes.iter().any(|c| c.object_id == "seed_m_65"));
    assert!(slice2.changes.iter().any(|c| c.object_id == "catchup_m"));

    // 2. 65-page incremental history replay resumes across slices too.
    let h1 = observe_with(&req("incremental", Some("905")), &mut mock_gmail).unwrap();
    assert!(!h1.complete);
    assert!(h1.terminal_cursor_ref.is_none());
    assert_eq!(h1.changes.len(), 64);
    let hcont = h1.continuation_ref.clone().expect("history slice 1 must return continuation_ref");

    let mut hr2 = req("incremental", Some("905"));
    hr2.page_ref = Some(hcont);
    let h2 = observe_with(&hr2, &mut mock_gmail).unwrap();
    assert!(h2.complete);
    assert!(h2.continuation_ref.is_none());
    assert_eq!(h2.terminal_cursor_ref.as_deref(), Some("970"));
    assert_eq!(h2.changes.len(), 1);
    assert_eq!(h2.changes[0].object_id, "hist_m_65");
}
