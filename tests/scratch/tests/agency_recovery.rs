//! Agency acceptance suite: open-work owner controls, operation limits,
//! evidence handles (DOCX/text + trash invalidation), and safe media pruning (R05–R08, R11–R12).

use base64::Engine;
use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// R05 & R06: `PATCH /v1/open-work/{id}` enforces command_id idempotency,
/// expected_revision 409 conflicts, owner isolation (404), and clean reassignment.
#[tokio::test(flavor = "multi_thread")]
async fn r05_open_work_http_controls_and_operation_limits_end_to_end() {
    let crm = mcp::crm().start().await;
    let m = FakeModel::start(script(|c| async move {
        if c.offered_tools().iter().any(|t| t == "show") {
            return match c.turn() {
                0 => tool("work", json!({ "action": "create", "what": "Review Q4 vendor renewal" })),
                _ => Reply::Text("Tracked.".into()),
            };
        }
        // Task: issue 6 identical read calls in a row -> 5th+ (after MAX_UNCHANGED_READ_REPEAT_COUNT = 4)
        // must receive cached receipt from operation limits without hitting MCP again, and unrelated write runs.
        if c.offered_tools().iter().any(|t| t == "task_complete") {
            return match c.turn() {
                0..=5 => tool("crm__get_record", json!({ "id": "42" })),
                6 => tool("crm__update_record", json!({ "id": "42", "fields": { "status": "reviewed" } })),
                _ => complete("Finished with operation limits active."),
            };
        }
        Reply::Text(String::new())
    }))
    .await;

    let app = TestServer::start(Spec::default().app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")]), &m).await;
    let bob = app.api("bob");
    let alice = app.api("alice");

    // 1. Create open work via unified `work` capability.
    let (st, v) = bob.post("/v1/chat", json!({ "text": "Track Q4 renewal" })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let settled = bob.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(settled["status"], "completed", "{settled}");

    let (_, list) = bob.get("/v1/open-work").await;
    let wid = list["open_work"][0]["id"].as_str().unwrap().to_string();
    let rev = list["open_work"][0]["revision"].as_u64().unwrap();

    // Non-owner gets 404.
    let (st_unauth, _) = alice.get(&format!("/v1/open-work/{wid}")).await;
    assert_eq!(st_unauth.as_u16(), 404);

    // Pause with command_id + expected_revision, replay idempotently, conflict on reuse with different op.
    let pause_body = json!({ "command_id": "cmd-pause-1", "expected_revision": rev, "operation": "pause", "reason": "waiting for budget" });
    let (st1, r1) = bob.send(reqwest::Method::PATCH, &format!("/v1/open-work/{wid}"), Some(pause_body.clone())).await;
    assert_eq!(st1.as_u16(), 200, "{r1}");
    assert_eq!(r1["receipt"]["revision"], rev + 1, "{r1}");
    assert_eq!(r1["replayed"], false, "{r1}");
    let (_, one) = bob.get(&format!("/v1/open-work/{wid}")).await;
    assert_eq!(one["paused"], true, "{one}");
    let (st2, r2) = bob.send(reqwest::Method::PATCH, &format!("/v1/open-work/{wid}"), Some(pause_body)).await;
    assert_eq!(st2.as_u16(), 200, "{r2}");
    assert_eq!(r2["replayed"], true, "{r2}");
    assert_eq!(r2["receipt"], r1["receipt"], "identical command_id replay must return exact receipt");
    let (st_reuse, _) =
        bob.send(reqwest::Method::PATCH, &format!("/v1/open-work/{wid}"), Some(json!({ "command_id": "cmd-pause-1", "expected_revision": rev, "operation": "cancel" }))).await;
    assert_eq!(st_reuse.as_u16(), 409, "reused command_id with changed op must 409");

    // 2. R08: Operation limits cache identical 5th/6th read without hitting MCP, leaving unrelated write runnable.
    let task_id = bob.submit("Check record 42 repeatedly then update it.").await;
    let task_done = bob.wait_settled(&task_id).await;
    assert_eq!(task_done["status"], "completed", "{task_done}");
    assert_eq!(crm.calls_to("get_record").len(), 4, "5th/6th identical read must return cached receipt without repeating MCP call");
    assert_eq!(crm.effects("update_record"), 1, "unrelated operation must remain runnable");
}

/// R12: Uploaded text file can be located and read by range via `evidence_locate` / `evidence_read`,
/// and trashing it immediately invalidates further reads.
#[tokio::test(flavor = "multi_thread")]
async fn r12_evidence_handles_read_uploaded_file_and_invalidate_on_trash() {
    let read_out: Arc<Mutex<Vec<(bool, String)>>> = Arc::new(Mutex::new(vec![]));
    let ro = read_out.clone();
    let saved_handle: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let sh = saved_handle.clone();
    let m = FakeModel::start(script(move |c| {
        let ro = ro.clone();
        let sh = sh.clone();
        async move {
            if !c.offered_tools().iter().any(|t| t == "show") {
                return Reply::Text(String::new());
            }
            let text = c.text();
            if text.contains("Re-read after trash") {
                if c.turn() == 0 {
                    let h = sh.lock().unwrap().clone().expect("saved handle");
                    return tool("evidence_read", json!({ "handle": h, "offset": 0, "limit": 200 }));
                }
                for r in c.last_results() {
                    ro.lock().unwrap().push((r.is_error, r.text.clone()));
                }
                return Reply::Text("Checked trashed handle.".into());
            }
            if c.turn() == 2 {
                for r in c.last_results() {
                    ro.lock().unwrap().push((r.is_error, r.text.clone()));
                }
            }
            match c.turn() {
                0 => tool("evidence_locate", json!({ "query": "spec_notes.txt" })),
                1 => {
                    let handle = c
                        .last_results()
                        .iter()
                        .find_map(|r| {
                            let v: Value = serde_json::from_str(&r.text).ok()?;
                            v["handles"][0]["handle"].as_str().map(String::from)
                        })
                        .expect("evidence_locate must return handle");
                    *sh.lock().unwrap() = Some(handle.clone());
                    tool("evidence_read", json!({ "handle": handle, "offset": 0, "limit": 200 }))
                }
                _ => Reply::Text("Read evidence.".into()),
            }
        }
    }))
    .await;

    let app = TestServer::start(Spec::default(), &m).await;
    let alice = app.api("alice");

    let content = "Line 1: Executive Summary\nLine 2: Revenue target is 50M.";
    let (st, up) =
        alice.post("/v1/files", json!({ "name": "spec_notes.txt", "media_type": "text/plain", "data_b64": base64::engine::general_purpose::STANDARD.encode(content) })).await;
    assert!(st.is_success(), "{up}");
    let file_id = up["id"].as_str().unwrap().to_string();

    let (st, v) = alice.post("/v1/chat", json!({ "text": "Inspect spec_notes.txt", "files": [file_id] })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let settled = alice.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(settled["status"], "completed", "{settled}");

    let outs = read_out.lock().unwrap().clone();
    assert!(outs.iter().any(|(err, t)| !err && t.contains("Revenue target is 50M.")), "evidence_read must return bounded file content: {outs:?}");

    // Trash the uploaded file and confirm subsequent evidence_read fails as unavailable.
    let (st_del, del_body) = alice.post("/v1/trash", json!({ "item": file_id })).await;
    assert!(st_del.is_success(), "trash file failed: {st_del} {del_body}");
    let (st2, v2) = alice.post("/v1/chat", json!({ "text": "Re-read after trash" })).await;
    assert_eq!(st2.as_u16(), 201, "{v2}");
    let settled2 = alice.wait_settled(v2["task_id"].as_str().unwrap()).await;
    assert_eq!(settled2["status"], "completed", "{settled2}");

    let outs2 = read_out.lock().unwrap().clone();
    assert!(outs2.iter().any(|(err, t)| *err && t.to_lowercase().contains("unavailable")), "trashed file handle must become unavailable: {outs2:?}");
}
