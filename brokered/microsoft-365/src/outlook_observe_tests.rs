//! S16 — Native Microsoft 365 Outlook observation adapter (`graph_messages_delta_v1`) tests:
//! - Reply beyond item 25 across paginated `@odata.nextLink`
//! - Empty continuation page (`value: []` with `@odata.nextLink`) followed cleanly to `@odata.deltaLink`
//! - Consistent `Prefer: IdType="ImmutableId"` on every Graph request
//! - Folder move (`@removed` with `reason: "changed"`) and repeated delta updates deduplicated
//! - Processing lag (HTTP 429 / 503) recorded as transient `provider_lag` gap
//! - Expired/reset delta token (HTTP 410) triggers full resync + explicit `history_lost` gap
//! - Foreign `@odata.nextLink` / `@odata.deltaLink` rejected with ZERO wrong-origin requests + `foreign_link` gap
//! - Complete delta always reports `completeness_basis = "eventual_delta"` (never certifies strict absence)
//! - `io.magnus/observe` never exposed in `tools/list` or `tools/call`

use super::*;
use magnus_brokered_kit::observe::{ObserveV1, ADAPTER_GRAPH_MESSAGES_DELTA_V1, OBSERVE_METHOD, PROTOCOL_V1};
use serde_json::json;

fn req(mode: &str, checkpoint: Option<&str>) -> ObserveV1 {
    ObserveV1 {
        protocol_version: PROTOCOL_V1.into(),
        adapter_kind: ADAPTER_GRAPH_MESSAGES_DELTA_V1.into(),
        mode: mode.into(),
        source_id: "outlook_inbox".into(),
        feed_ref: "feed_outlook_1".into(),
        connection_generation: 1,
        definition_revision: "def_1".into(),
        resource_selector: json!({ "folder": "inbox" }),
        expected_checkpoint: checkpoint.map(String::from),
        page_ref: None,
        target_interval: None,
        verification_ref: None,
    }
}

fn graph_msg(id: &str, change_key: &str, conv: &str, from: &str, subject: &str, is_draft: bool) -> Value {
    json!({
        "id": id,
        "changeKey": change_key,
        "conversationId": conv,
        "internetMessageId": format!("<{id}@outlook.example>"),
        "receivedDateTime": "2026-12-24T12:00:00Z",
        "lastModifiedDateTime": "2026-12-24T12:00:01Z",
        "from": { "emailAddress": { "address": from } },
        "toRecipients": [{ "emailAddress": { "address": "mo@contoso.com" } }],
        "ccRecipients": [],
        "replyTo": [],
        "isDraft": is_draft,
        "parentFolderId": "inbox-id",
        "subject": subject,
        "bodyPreview": "Preview text",
        "internetMessageHeaders": [
            { "name": "In-Reply-To", "value": "<root@contoso.com>" },
            { "name": "References", "value": "<root@contoso.com>" }
        ]
    })
}

/// S16a: Reply beyond item 25, empty continuation page, ImmutableId header on every call,
/// folder move, repeated delta deduplication, and eventual_delta completeness basis.
#[test]
fn s16_beyond_25_empty_page_folder_move_repeated_delta_and_eventual_basis() {
    let p1_items: Vec<Value> = (1..=25).map(|i| graph_msg(&format!("imm-{i}"), "ck1", "conv-1", "client@vendor.com", "Update", false)).collect();
    let p3_items = vec![
        // Item 26 beyond page size 25:
        graph_msg("imm-26", "ck1", "conv-26", "partner@vendor.com", "Re: Deal", false),
        // Duplicate of imm-26 with identical changeKey -> deduplicated!
        graph_msg("imm-26", "ck1", "conv-26", "partner@vendor.com", "Re: Deal", false),
        // Self-sent outbound message -> classified as outbound!
        graph_msg("imm-self", "ck1", "conv-26", "MO@contoso.com", "Re: Deal", false),
        // Folder move out of inbox (`@removed` with `reason: "changed"`):
        json!({ "id": "imm-moved", "@removed": { "reason": "changed" } }),
    ];

    let mut seen_headers: Vec<Vec<(String, String)>> = Vec::new();
    let page = observe_with(&req("seed", None), &mut |path, headers| {
        seen_headers.push(headers.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect());
        assert!(headers.contains(&PREFER_IMMUTABLE_ID), "every Graph call must send Prefer: IdType=\"ImmutableId\"");
        if path.starts_with("/v1.0/me?$select=") {
            return Ok(GraphReply { status: 200, json: json!({ "mail": "mo@contoso.com", "userPrincipalName": "mo@contoso.com" }), retry_after: None });
        }
        if path.contains("/messages/delta?") && !path.contains("skiptoken=") {
            return Ok(GraphReply {
                status: 200,
                json: json!({
                    "value": p1_items,
                    "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$skiptoken=page2_empty"
                }),
                retry_after: None,
            });
        }
        if path.contains("skiptoken=page2_empty") {
            // Empty continuation page with another nextLink!
            return Ok(GraphReply {
                status: 200,
                json: json!({
                    "value": [],
                    "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$skiptoken=page3"
                }),
                retry_after: None,
            });
        }
        if path.contains("skiptoken=page3") {
            return Ok(GraphReply {
                status: 200,
                json: json!({
                    "value": p3_items,
                    "@odata.deltaLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=final_tok"
                }),
                retry_after: None,
            });
        }
        panic!("unexpected path: {path}");
    })
    .unwrap();

    assert!(page.complete);
    assert!(page.gaps.is_empty());
    assert_eq!(page.completeness_basis, "eventual_delta", "complete delta alone never certifies strict absence");
    assert_eq!(page.terminal_cursor_ref.as_deref(), Some("https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=final_tok"));
    // 25 + 1 (imm-26 deduped) + 1 (imm-self) + 1 (imm-moved) = 28
    assert_eq!(page.changes.len(), 28);
    assert_eq!(page.changes.iter().find(|c| c.object_id == "imm-26").unwrap().direction, "inbound");
    assert_eq!(page.changes.iter().find(|c| c.object_id == "imm-self").unwrap().direction, "outbound");
    assert_eq!(page.changes.iter().find(|c| c.object_id == "imm-moved").unwrap().change_kind, "moved");
    assert_eq!(seen_headers.len(), 4);
}

/// S16b: Expired/reset delta token (HTTP 410) triggers full resync + explicit `history_lost` gap.
#[test]
fn s16_expired_delta_token_resyncs_with_history_lost_gap() {
    let old_delta = "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=expired_tok";
    let page = observe_with(&req("incremental", Some(old_delta)), &mut |path, _headers| {
        if path.starts_with("/v1.0/me?$select=") {
            return Ok(GraphReply { status: 200, json: json!({ "mail": "mo@contoso.com" }), retry_after: None });
        }
        if path.contains("deltatoken=expired_tok") {
            return Ok(GraphReply { status: 410, json: json!({ "error": { "code": "syncStateNotFound" } }), retry_after: None });
        }
        if path.starts_with("/v1.0/me/mailFolders/inbox/messages/delta?$select=") {
            return Ok(GraphReply {
                status: 200,
                json: json!({
                    "value": [graph_msg("imm-resync", "ck9", "conv-9", "alice@partner.com", "Resynced", false)],
                    "@odata.deltaLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=fresh_tok"
                }),
                retry_after: None,
            });
        }
        panic!("unexpected path: {path}");
    })
    .unwrap();

    assert!(page.complete);
    assert!(page.gaps.iter().any(|g| g.kind == "history_lost"), "410 reset must record history_lost gap");
    assert_eq!(page.completeness_basis, "incomplete", "gap prevents even clean eventual_delta");
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].object_id, "imm-resync");
}

/// S16c: Foreign `@odata.nextLink` is rejected with ZERO wrong-origin requests and a `foreign_link` gap;
/// HTTP 429 throttling records a transient `provider_lag` gap.
#[test]
fn s16_foreign_link_rejected_without_wrong_origin_request_and_lag_recorded() {
    let mut requests = Vec::new();
    let page_foreign = observe_with(&req("seed", None), &mut |path, _headers| {
        requests.push(path.to_string());
        if path.starts_with("/v1.0/me?$select=") {
            return Ok(GraphReply { status: 200, json: json!({ "mail": "mo@contoso.com" }), retry_after: None });
        }
        Ok(GraphReply {
            status: 200,
            json: json!({
                "value": [],
                "@odata.nextLink": "https://evil.attacker.example/v1.0/me/mailFolders/inbox/messages/delta?$skiptoken=steal"
            }),
            retry_after: None,
        })
    })
    .unwrap();

    assert!(!page_foreign.complete);
    assert!(page_foreign.terminal_cursor_ref.is_none());
    assert!(page_foreign.gaps.iter().any(|g| g.kind == "foreign_link"));
    assert!(requests.iter().all(|p| !p.contains("attacker") && !p.contains("steal")), "must NEVER follow foreign link: {requests:?}");

    // Out-of-scope Graph path (another user's mailbox) is also rejected before any call.
    assert!(validate_graph_link("https://graph.microsoft.com/v1.0/users/victim@contoso.com/messages/delta").is_err());
    assert!(validate_graph_link("https://graph.microsoft.com.evil.com/v1.0/me/mailFolders/inbox/messages/delta").is_err());
    assert!(validate_graph_link("http://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta").is_err());

    // HTTP 429 throttling records transient provider_lag gap.
    let page_lag = observe_with(&req("seed", None), &mut |path, _headers| {
        if path.starts_with("/v1.0/me?$select=") {
            return Ok(GraphReply { status: 200, json: json!({ "mail": "mo@contoso.com" }), retry_after: None });
        }
        Ok(GraphReply { status: 429, json: json!({ "error": { "code": "TooManyRequests" } }), retry_after: Some("30".into()) })
    })
    .unwrap();
    assert!(!page_lag.complete);
    assert!(page_lag.gaps.iter().any(|g| g.kind == "provider_lag" && g.transient));
}

/// S16d: `io.magnus/observe` is strictly excluded from `tools/list` and `tools/call`.
#[test]
fn s16_observe_rpc_never_exposed_in_agent_tool_catalog() {
    let tools = crate::tools();
    let list_resp =
        magnus_brokered_kit::answer_with_observer(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }), "magnus-microsoft-365", &tools, Some(observe))
            .unwrap();
    let names: Vec<&str> = list_resp["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(!names.iter().any(|n| n.contains("observe")), "observe must never appear in tools/list");

    let call_resp = magnus_brokered_kit::answer_with_observer(
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": OBSERVE_METHOD, "arguments": {}, "_meta": { "io.magnus/access-token": "t" } } }),
        "magnus-microsoft-365",
        &tools,
        Some(observe),
    )
    .unwrap();
    assert_eq!(call_resp["result"]["isError"], true, "tools/call must reject observe");
}

/// R16: A 65-page Outlook delta sync resumes via `continuation_ref` across slices,
/// preserving items 1..=65 and advancing `terminal_cursor_ref` only on the final slice.
#[test]
fn r16_outlook_65_page_resumable_sync() {
    let mut mock_graph = |path: &str, headers: &[(&str, &str)]| -> Result<GraphReply, Failure> {
        assert!(headers.contains(&PREFER_IMMUTABLE_ID));
        if path.starts_with("/v1.0/me?$select=") {
            return Ok(GraphReply { status: 200, json: json!({ "mail": "mo@contoso.com" }), retry_after: None });
        }
        let page_num: usize = path.split("skiptoken=p").nth(1).and_then(|s| s.split('&').next()).and_then(|s| s.parse().ok()).unwrap_or(1);
        let item = graph_msg(&format!("imm_p{page_num}"), &format!("ck{page_num}"), &format!("conv_{page_num}"), "client@vendor.com", "Update", false);
        let body = if page_num < 65 {
            json!({
                "value": [item],
                "@odata.nextLink": format!("https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$skiptoken=p{}", page_num + 1)
            })
        } else {
            json!({
                "value": [item],
                "@odata.deltaLink": "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=final_65"
            })
        };
        Ok(GraphReply { status: 200, json: body, retry_after: None })
    };

    let slice1 = observe_with(&req("seed", None), &mut mock_graph).unwrap();
    assert!(!slice1.complete);
    assert!(slice1.terminal_cursor_ref.is_none(), "terminal cursor must not advance before final deltaLink");
    assert!(slice1.gaps.is_empty(), "resumable slice must not record permanent gap");
    assert_eq!(slice1.changes.len(), 64);
    let cont = slice1.continuation_ref.clone().expect("slice 1 must return continuation_ref");
    assert!(cont.contains("skiptoken=p65"), "continuation_ref must point to page 65: {cont}");

    let mut r2 = req("seed", None);
    r2.page_ref = Some(cont);
    let slice2 = observe_with(&r2, &mut mock_graph).unwrap();
    assert!(slice2.complete);
    assert!(slice2.continuation_ref.is_none());
    assert!(slice2.gaps.is_empty());
    assert_eq!(slice2.completeness_basis, "eventual_delta");
    assert_eq!(slice2.terminal_cursor_ref.as_deref(), Some("https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=final_65"));
    assert_eq!(slice2.changes.len(), 1);
    assert_eq!(slice2.changes[0].object_id, "imm_p65");
}
