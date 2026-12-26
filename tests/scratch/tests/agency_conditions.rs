//! Agency acceptance suite: conditional sends & staged command fencing (R09, R21).
//! - R21: Strict `unless_reply: true` and `before_dispatch: true` refused at
//!   `plan_send` capability surface when no source certifies strict negative
//!   absence, with zero advice to drop the condition.
//! - Planned send approval/edit/cancel semantics preserve exact revisions.

use magnus_invariants::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

fn secs_from_now(s: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[tokio::test(flavor = "multi_thread")]
async fn r21_conditional_plan_refusal_and_unconditional_cancel_fencing() {
    let mail = mcp::mail().start().await;
    let at = secs_from_now(3600);
    let refused: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
    let rc = refused.clone();
    let m = FakeModel::start(script(move |c| {
        let (at, rc) = (at.clone(), rc.clone());
        async move {
            if !c.offered_tools().iter().any(|t| t == "show") {
                return Reply::Text(String::new());
            }
            if c.turn() == 1 {
                for r in c.last_results() {
                    if r.is_error {
                        rc.lock().unwrap().push(r.text.clone());
                    }
                }
            }
            match c.turn() {
                0 => tool(
                    "plan_send",
                    json!({
                        "tool": "mail__send",
                        "input": { "to": "dana@corp.example", "subject": "Check", "body": "Checking in." },
                        "at": at,
                        "unless_reply": true
                    }),
                ),
                1 => tool(
                    "plan_send",
                    json!({
                        "tool": "mail__send",
                        "input": { "to": "dana@corp.example", "subject": "Later", "body": "Scheduled note." },
                        "at": at,
                        "unless_reply": false
                    }),
                ),
                _ => Reply::Text("Handled.".into()),
            }
        }
    }))
    .await;

    let spec = Spec::default().app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")]).proactive(json!({ "on": true })).watch_poll(
        "mail",
        "list_inbox",
        "/messages",
        "subject",
        5,
    );
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send"))).await.is_success());

    let (st, v) = alice.post("/v1/chat", json!({ "text": "Plan follow-up" })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let settled = alice.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(settled["status"], "completed", "{settled}");

    let errs = refused.lock().unwrap().clone();
    assert_eq!(errs.len(), 1, "uncertified unless_reply must be refused: {errs:?}");
    assert!(!errs[0].to_lowercase().contains("without unless_reply"), "must never advise dropping condition: {}", errs[0]);

    // Verify unconditional plan staged cleanly and rejects unauthorized cross-owner approval/cancel.
    let (_, listed) = alice.get("/v1/staged").await;
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{listed}");
    let sid = items[0]["id"].as_str().unwrap();

    let (st_bob, _) = app.api("bob").post(&format!("/v1/staged/{sid}"), json!({ "outcome": "sent" })).await;
    assert!(st_bob.as_u16() == 404 || st_bob.as_u16() == 403, "non-owner must not approve alice's staged send: {st_bob}");

    let (st_cancel, _) = alice.post(&format!("/v1/staged/{sid}"), json!({ "outcome": "discarded" })).await;
    assert!(st_cancel.is_success());
    assert_eq!(mail.effects("send"), 0);
}
