//! Approved plans (`staging/plan.rs`) and strict conditional capability boundary (R21):
//! - Unconditional planned sends (`unless_reply: false`) stay staged until the
//!   owner approves them, then dispatch on time through the boundary.
//! - Conditional planned sends (`unless_reply: true` or `before_dispatch: true`)
//!   on an uncertified source are factually refused at `plan_send` with zero
//!   advice to drop the condition and zero outbound sends.

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PASS: &str = "You keep the person's long-term memory";

fn said(c: &Conversation) -> String {
    let first = c.messages().first().cloned().unwrap_or_default();
    first["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

fn secs_from_now(s: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn chat(api: &Api, text: &str) {
    let (st, v) = api.post("/v1/chat", json!({ "text": text })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let t = api.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(t["status"], "completed", "{t}");
}

async fn planned(api: &Api) -> Vec<Value> {
    let (_, v) = api.get("/v1/staged").await;
    v["items"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| i["plan"].is_object()).collect()
}

fn is_chat(c: &Conversation) -> bool {
    c.offered_tools().iter().any(|t| t == "show")
}

fn is_review(c: &Conversation) -> bool {
    c.offered_tools().iter().any(|t| t == "observe")
}

fn model(turns: impl Fn(&str, usize, &Conversation) -> Reply + Send + Sync + 'static) -> model::Script {
    let turns = Arc::new(turns);
    script(move |c| {
        let turns = turns.clone();
        async move {
            let sys = c.body["system"].to_string();
            if sys.contains(PASS) {
                return Reply::Text(String::new());
            }
            if is_review(&c) {
                return Reply::Text("Reviewed quietly.".into());
            }
            if is_chat(&c) {
                return turns(&said(&c), c.turn(), &c);
            }
            tool("task_fail", json!({ "reason": "not under test" }))
        }
    })
}

fn mail_spec(mail: &FakeMcp) -> Spec {
    Spec::default().app("mail", mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")])
}

/// Unconditional planned send waits for approval and dispatches cleanly once due.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_unconditional_plan_dispatches_on_time() {
    let mail = mcp::mail().start().await;
    let at = secs_from_now(15);
    let m = FakeModel::start(model(move |said, turn, _| match (said.contains("Send summary"), turn) {
        (true, 0) => tool(
            "plan_send",
            json!({
                "tool": "mail__send",
                "input": { "to": "dana@corp.example", "subject": "Q3 summary", "body": "Q3 revenue was 41.7M." },
                "at": at.clone(),
                "unless_reply": false
            }),
        ),
        _ => Reply::Text("Planned.".into()),
    }))
    .await;
    let app = TestServer::start(mail_spec(&mail).proactive(json!({ "on": true })), &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send"))).await.is_success());

    chat(&alice, "Send summary to Dana later.").await;
    let plans = planned(&alice).await;
    assert_eq!(plans.len(), 1, "expected 1 staged plan: {plans:?}");
    let pid = plans[0]["id"].as_str().unwrap();
    let (st, v) = alice.post(&format!("/v1/staged/{pid}"), json!({ "outcome": "sent", "scope": "once" })).await;
    assert!(st.is_success() && v["approved"] == true, "{v}");

    eventually("unconditional planned send dispatched", Duration::from_secs(90), || async { (mail.effects("send") == 1).then_some(()) }).await;
    assert!(mail.world()["sent"].to_string().contains("dana@corp.example"));
    assert!(planned(&alice).await.is_empty());
}

/// R21: Attempting `plan_send` with `unless_reply: true` or `before_dispatch: true`
/// on an uncertified source is factually refused at the capability surface with
/// zero drop-condition advice, zero outbound sends, while an unconditional
/// control on the same app still dispatches.
#[tokio::test(flavor = "multi_thread")]
async fn uncertified_conditional_plan_is_factually_refused_while_unconditional_control_dispatches() {
    let mail = mcp::mail().start().await;
    let at_cond = secs_from_now(20);
    let at_ctrl = secs_from_now(18);
    let refusals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
    let ref_c = refusals.clone();
    let m = FakeModel::start(model(move |said, turn, c| {
        if said.contains("Conditional and control") {
            if turn == 1 || turn == 2 {
                for r in c.last_results() {
                    if r.is_error {
                        ref_c.lock().unwrap().push(r.text.clone());
                    }
                }
            }
            return match turn {
                0 => tool(
                    "plan_send",
                    json!({
                        "tool": "mail__send",
                        "input": { "to": "dana@corp.example", "subject": "Conditional check", "body": "Only if no reply." },
                        "at": at_cond.clone(),
                        "unless_reply": true
                    }),
                ),
                1 => tool(
                    "plan_send",
                    json!({
                        "tool": "mail__send",
                        "input": { "to": "dana@corp.example", "subject": "Before dispatch", "body": "Only if no reply." },
                        "at": at_cond.clone(),
                        "unless_reply": true,
                        "before_dispatch": true
                    }),
                ),
                2 => tool(
                    "plan_send",
                    json!({
                        "tool": "mail__send",
                        "input": { "to": "control@corp.example", "subject": "Unconditional control", "body": "Always sends." },
                        "at": at_ctrl.clone(),
                        "unless_reply": false
                    }),
                ),
                _ => Reply::Text("Done.".into()),
            };
        }
        Reply::Text("Ok.".into())
    }))
    .await;
    let spec = mail_spec(&mail).proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).watch_poll("mail", "list_inbox", "/messages", "subject", 1);
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send"))).await.is_success());

    chat(&alice, "Conditional and control sends.").await;
    let got_refusals = refusals.lock().unwrap().clone();
    assert_eq!(got_refusals.len(), 2, "both unless_reply and before_dispatch must be refused on uncertified source: {got_refusals:?}");
    for r in &got_refusals {
        let lower = r.to_lowercase();
        assert!(!lower.contains("without unless_reply"), "refusal must never advise dropping the condition: {r}");
        assert!(lower.contains("not supported"), "refusal must state capability absence factually: {r}");
    }

    let plans = planned(&alice).await;
    assert_eq!(plans.len(), 1, "only unconditional control should be staged: {plans:?}");
    assert_eq!(plans[0]["plan"]["unless_reply"], false);
    let pid = plans[0]["id"].as_str().unwrap();
    let (st, v) = alice.post(&format!("/v1/staged/{pid}"), json!({ "outcome": "sent", "scope": "once" })).await;
    assert!(st.is_success() && v["approved"] == true, "{v}");

    eventually("unconditional control dispatched", Duration::from_secs(90), || async { (mail.effects("send") == 1).then_some(()) }).await;
    never("no extra send occurred", Duration::from_secs(10), || async { mail.effects("send") > 1 }).await;
    assert!(mail.world()["sent"].to_string().contains("control@corp.example"));
    assert!(!mail.world()["sent"].to_string().contains("dana@corp.example"));
}
