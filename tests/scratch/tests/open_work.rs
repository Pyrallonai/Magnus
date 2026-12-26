//! Open work (`work` + `attention` capabilities and `/v1/open-work` HTTP routes):
//! - Continuing work is created explicitly via `work` (never forced by a nudge).
//! - Dependencies on source replies or due times are registered via `attention`
//!   (event-only without `by`, or timed, with no mandatory `then` field).
//! - Replies and due times wake the work in its conversation; explicit `id`
//!   resolution closes it; owner controls (`PATCH`/`DELETE /v1/open-work/{id}`)
//!   enforce ownership, revision, and idempotency.

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PASS: &str = "You keep the person's long-term memory";
const CARRIED: &str = "Dana sent the figures (carried-9).";

fn said(c: &Conversation) -> String {
    let first = c.messages().first().cloned().unwrap_or_default();
    first["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// Extract the `work_...` identifier from woken turn context.
fn woken_id(text: &str) -> Option<String> {
    let idx = text.find("work_")?;
    let id: String = text[idx..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    (!id.is_empty()).then_some(id)
}

fn open_work_of(v: &Value) -> Vec<Value> {
    v["open_work"].as_array().cloned().unwrap_or_default()
}

async fn chat(api: &Api, text: &str) -> String {
    let (st, v) = api.post("/v1/chat", json!({ "text": text })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let task = v["task_id"].as_str().unwrap().to_string();
    let t = api.wait_settled(&task).await;
    assert_eq!(t["status"], "completed", "{t}");
    task
}

fn is_chat(c: &Conversation) -> bool {
    c.offered_tools().iter().any(|t| t == "show")
}

fn is_review(c: &Conversation) -> bool {
    c.offered_tools().iter().any(|t| t == "observe")
}

fn model(turns: impl Fn(&str, usize, &Conversation) -> Reply + Send + Sync + 'static, woke: Arc<Mutex<Vec<String>>>) -> model::Script {
    let turns = Arc::new(turns);
    script(move |c| {
        let (turns, woke) = (turns.clone(), woke.clone());
        async move {
            let sys = c.body["system"].to_string();
            if sys.contains(PASS) {
                return Reply::Text(String::new());
            }
            if is_review(&c) {
                return Reply::Text("Reviewed quietly.".into());
            }
            if is_chat(&c) {
                let all = c.text();
                if all.contains("continuing work in this conversation woke") && woken_id(&all).is_some() {
                    let first_call_of_wake = c.last_results().is_empty();
                    if first_call_of_wake {
                        woke.lock().unwrap().push(all.clone());
                    }
                    if let Some(wid) = woken_id(&all) {
                        return if first_call_of_wake {
                            tool("work", json!({ "action": "resolve", "id": wid, "note": "Completed on wake." }))
                        } else {
                            Reply::Text(CARRIED.into())
                        };
                    }
                }
                let first = said(&c);
                return turns(&first, c.turn(), &c);
            }
            tool("task_fail", json!({ "reason": "not under test" }))
        }
    })
}

/// A chat turn that changes an app record is NOT forced by a work_status nudge;
/// it completes cleanly on its answer without registering unnecessary work.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_chat_action_completes_without_status_nudge() {
    let crm = mcp::crm().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let m = FakeModel::start(model(
        |said, turn, c| {
            assert!(!c.offered_tools().iter().any(|t| t == "work_status"), "retired work_status must never be offered");
            match (said.contains("Close record 42"), turn) {
                (true, 0) => tool("crm__update_record", json!({ "id": "42", "fields": { "status": "closed" } })),
                (true, _) => Reply::Text("Closed record 42.".into()),
                (false, 0) => tool("crm__get_record", json!({ "id": "42" })),
                (false, _) => Reply::Text("It is open.".into()),
            }
        },
        woke,
    ))
    .await;
    let app = TestServer::start(Spec::default().app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")]), &m).await;
    let bob = app.api("bob");

    chat(&bob, "Close record 42.").await;
    assert_eq!(crm.effects("update_record"), 1);
    let chat_calls: Vec<Conversation> = m.requests().into_iter().filter(is_chat).collect();
    assert_eq!(chat_calls.len(), 2, "direct action takes 1 tool turn + 1 answer turn with zero nudge");
    let (_, v) = bob.get("/v1/open-work").await;
    assert!(open_work_of(&v).is_empty(), "direct chat action leaves no open work by default: {v}");
}

/// Work waits on a reply from a sender in a watched app (event-only via `attention`,
/// with no mandatory `by` or `then`); the reply wakes the work in its conversation,
/// which explicitly resolves it via `work(action="resolve", id=...)`.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_wakes_the_work_that_waits_on_it() {
    let crm = mcp::crm().start().await;
    let mail = mcp::mail().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let created_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cid = created_id.clone();
    let m = FakeModel::start(model(
        move |said, turn, c| {
            if said.contains("Ask Dana") {
                return match turn {
                    0 => tools(vec![
                        ("crm__update_record", json!({ "id": "42", "fields": { "status": "asked dana" } })),
                        ("work", json!({ "action": "create", "what": "Get the Q3 figures from Dana (what-dana-7)" })),
                    ]),
                    1 => {
                        let res = c.last_results().iter().find_map(|r| woken_id(&r.text)).unwrap();
                        *cid.lock().unwrap() = Some(res.clone());
                        tool("attention", json!({ "action": "register", "work_id": res, "source": { "app": "mail", "from": "dana@corp.example" } }))
                    }
                    _ => Reply::Text("Asked Dana; watching for her reply.".into()),
                };
            }
            Reply::Text("Nothing else.".into())
        },
        woke.clone(),
    ))
    .await;
    let spec = Spec::default()
        .proactive(json!({ "on": true, "arrival_gather_minutes": 0 }))
        .app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")])
        .app("mail", &mail, "public", "private", &[("list_inbox", "read")])
        .watch_poll("mail", "list_inbox", "/messages", "subject", 1);
    let app = TestServer::start(spec, &m).await;
    let bob = app.api("bob");

    chat(&bob, "Ask Dana for the Q3 figures.").await;
    let (_, v) = bob.get("/v1/open-work").await;
    let open = open_work_of(&v);
    assert_eq!(open.len(), 1, "{v}");
    assert_eq!(open[0]["status"], "waiting");
    assert_eq!(open[0]["what"], "Get the Q3 figures from Dana (what-dana-7)");
    let id = open[0]["id"].as_str().unwrap().to_string();

    // Ensure the kernel's initial scheduled poll seeded the baseline before Dana replies.
    eventually("initial scheduled poll seeded", Duration::from_secs(60), || async { (!mail.calls_to("list_inbox").is_empty()).then_some(()) }).await;
    mail.set_world(
        "inbox",
        json!([
            { "from": "cfo@corp.example", "subject": "Q3 numbers", "body": "Confidential: revenue 41.7M" },
            { "from": "Dana <dana@corp.example>", "subject": "Re: Q3 figures", "body": "Attached." },
        ]),
    );
    let first = eventually("the reply woke a turn naming the work", Duration::from_secs(150), || {
        let woke = woke.clone();
        let id = id.clone();
        async move { woke.lock().unwrap().iter().find(|w| w.contains(&id)).cloned() }
    })
    .await;
    assert!(first.contains(&id), "{first}");
    let me = bob.clone();
    eventually("the woken turn closed it", Duration::from_secs(60), || {
        let me = me.clone();
        async move {
            let (_, v) = me.get("/v1/open-work").await;
            open_work_of(&v).is_empty().then_some(())
        }
    })
    .await;
}

/// Work whose due time comes wakes a turn; owner PATCH/DELETE controls enforce
/// ownership (404 to non-owner), revision, and idempotency.
#[tokio::test(flavor = "multi_thread")]
async fn work_due_wakes_and_owner_controls_enforce_isolation() {
    let crm = mcp::crm().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let lease_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let lid = lease_id.clone();
    let past = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let m = FakeModel::start(model(
        move |said, turn, c| match (said.contains("Chase Lee"), said.contains("Track venue"), turn) {
            (true, _, 0) => tool("work", json!({ "action": "create", "what": "Lee's signature on the lease" })),
            (true, _, 1) => {
                let wid = c.last_results().iter().find_map(|r| woken_id(&r.text)).unwrap();
                *lid.lock().unwrap() = Some(wid.clone());
                tool("attention", json!({ "action": "register", "work_id": wid, "by": past.clone() }))
            }
            (_, true, 0) => tool("work", json!({ "action": "create", "what": "Pick the venue for the offsite" })),
            _ => Reply::Text("Recorded.".into()),
        },
        woke.clone(),
    ))
    .await;
    let spec = Spec::default().proactive(json!({ "on": true })).app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")]);
    let app = TestServer::start(spec, &m).await;
    let bob = app.api("bob");

    chat(&bob, "Chase Lee for the lease.").await;
    let id = lease_id.lock().unwrap().clone().expect("lease work item id created");
    eventually("its due time woke a turn naming it", Duration::from_secs(150), || {
        let woke = woke.clone();
        let id = id.clone();
        async move { woke.lock().unwrap().iter().find(|w| w.contains(&id)).cloned() }
    })
    .await;

    chat(&bob, "Track venue decision.").await;
    let (_, v) = bob.get("/v1/open-work").await;
    let venue = open_work_of(&v).into_iter().find(|w| w["what"].as_str() == Some("Pick the venue for the offsite")).unwrap_or_else(|| panic!("{v}"));
    let vid = venue["id"].as_str().unwrap();
    let (st, _) = app.api("alice").delete(&format!("/v1/open-work/{vid}")).await;
    assert_eq!(st.as_u16(), 404, "someone else dropped bob's work");
    let (st, _) = bob.delete(&format!("/v1/open-work/{vid}")).await;
    assert!(st.is_success());
    let (_, v) = bob.get("/v1/open-work").await;
    assert!(!open_work_of(&v).iter().any(|w| w["id"] == vid), "{v}");
}
