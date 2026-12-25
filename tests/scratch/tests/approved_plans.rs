//! Approved plans (decisions/2026-11-29-open-work-and-approved-plans.md):
//! Magnus plans a message for later with `plan_send`, staged like any
//! send. Nothing goes until the person approves it; once they have, it goes
//! at its time without them. A reply its work waits on stops it first, and
//! wakes the work in its conversation.

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CHAT: &str = "talking with the person you work for in a chat";
const PASS: &str = "You keep the person's long-term memory";
const REVIEW: &str = "reviewing one person's state";
const WOKE: &str = "The open work that woke this turn";
const TURN: &str = "open work you recorded in this conversation woke";
const STOPPED: &str = "did not go: the reply came first";

fn said(c: &Conversation) -> String {
    let first = c.messages().first().cloned().unwrap_or_default();
    first["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

fn done(summary: &str) -> Reply {
    tool("task_complete", json!({ "summary": summary, "deliverable": [{ "type": "text", "text": summary }] }))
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
    v["items"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| !i["plan"].is_null()).collect()
}

/// Chat turns follow `turns`; a turn woken for open work keeps its text in
/// `woke` and finishes; reviews and the memory pass finish quietly.
fn model(turns: impl Fn(&str, usize) -> Reply + Send + Sync + 'static, woke: Arc<Mutex<Vec<String>>>) -> model::Script {
    let turns = Arc::new(turns);
    script(move |c| {
        let (turns, woke) = (turns.clone(), woke.clone());
        async move {
            let sys = c.body["system"].to_string();
            if sys.contains(PASS) {
                return Reply::Text(String::new());
            }
            if sys.contains(REVIEW) {
                return done("Reviewed.");
            }
            if sys.contains(CHAT) && c.text().contains(TURN) {
                if c.turn() == 0 {
                    woke.lock().unwrap().push(c.text());
                }
                return Reply::Text("Dana replied.".into());
            }
            if sys.contains(CHAT) {
                return turns(&said(&c), c.turn());
            }
            tool("task_fail", json!({ "reason": "not under test" }))
        }
    })
}

fn mail_spec(mail: &FakeMcp) -> Spec {
    Spec::default().app("mail", mail, "public", "private", &[("list_inbox", "read"), ("send", "irreversible")])
}

/// A planned send waits for the person's Approve, and once approved goes at
/// its time, exactly as planned, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_planned_send_goes_at_its_time_only_once_approved() {
    let mail = mcp::mail().start().await;
    let at = secs_from_now(8);
    let m = FakeModel::start(model(
        move |said, turn| match (said.contains("Ask Jazlyn"), turn) {
            (true, 0) => tool(
                "plan_send",
                json!({
                    "tool": "mail__send",
                    "input": { "to": "jazlyn@corp.example", "subject": "Q3 figures", "body": "Could you send me the Q3 figures? (plan-body-1)" },
                    "at": at.clone(),
                }),
            ),
            _ => Reply::Text("Planned: it goes once you approve it.".into()),
        },
        Arc::new(Mutex::new(vec![])),
    ))
    .await;
    let app = TestServer::start(mail_spec(&mail), &m).await;
    let policy = org_policy(&permit_execute("mail__send"));
    assert!(app.api("alice").put_policy("org", &policy).await.is_success());
    let bob = app.api("alice");

    chat(&bob, "Ask Jazlyn for the Q3 figures this afternoon.").await;
    let plans = planned(&bob).await;
    assert_eq!(
        plans.len(),
        1,
        "nothing planned; the model was told: {}",
        m.requests().into_iter().rev().find(|c| c.body["system"].to_string().contains(CHAT)).map(|c| c.text()).unwrap_or_default()
    );
    assert!(plans[0]["plan"]["approved_by"].is_null());
    assert!(plans[0].to_string().contains("jazlyn@corp.example"), "the card does not say where it goes: {}", plans[0]);
    let id = plans[0]["id"].as_str().unwrap().to_string();

    never("a plan went out before the person approved it", Duration::from_secs(12), || async { mail.effects("send") > 0 }).await;

    let (st, v) = bob.post(&format!("/v1/staged/{id}"), json!({ "outcome": "sent", "scope": "once" })).await;
    assert!(st.is_success() && v["approved"] == true, "{v}");
    eventually("the approved plan went at its time", Duration::from_secs(60), || async { (mail.effects("send") == 1).then_some(()) }).await;
    assert!(mail.world()["sent"].to_string().contains("plan-body-1"), "what went is not what was approved");
    let me = bob.clone();
    eventually("the plan left the person's list", Duration::from_secs(20), || {
        let me = me.clone();
        async move { planned(&me).await.is_empty().then_some(()) }
    })
    .await;
    never("an approved plan went out twice", Duration::from_secs(5), || async { mail.effects("send") > 1 }).await;
}

/// The reply the work waits on comes before the plan's time: the plan does
/// not go, and the turn woken in the work's conversation says so.
#[tokio::test(flavor = "multi_thread")]
async fn the_reply_the_work_waits_on_stops_its_plan_and_wakes_the_work() {
    let mail = mcp::mail().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let at = secs_from_now(3600);
    let m = FakeModel::start(model(
        move |said, turn| match (said.contains("Ask Dana"), turn) {
            (true, 0) => tool(
                "work_status",
                json!({
                    "status": "waiting", "what": "Get the Q3 figures from Dana",
                    "waiting_on": { "app": "mail", "from": "dana@corp.example" },
                    "by": "tomorrow at 9am", "then": "Ask Jazlyn instead"
                }),
            ),
            (true, 1) => tool(
                "plan_send",
                json!({
                    "tool": "mail__send",
                    "input": { "to": "jazlyn@corp.example", "subject": "Q3 figures", "body": "Dana is away: could you send the Q3 figures?" },
                    "at": at.clone(), "unless_reply": true,
                }),
            ),
            (true, 2) => tool("mail__list_inbox", json!({})),
            _ => Reply::Text("I will ask Jazlyn if Dana does not reply.".into()),
        },
        woke.clone(),
    ))
    .await;
    let spec = mail_spec(&mail).proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).watch_poll("mail", "list_inbox", "/messages", "subject", 1);
    let app = TestServer::start(spec, &m).await;
    let policy = org_policy(&permit_execute("mail__send"));
    assert!(app.api("alice").put_policy("org", &policy).await.is_success());
    let bob = app.api("alice");

    chat(&bob, "Ask Dana for the Q3 figures; if she does not answer, Jazlyn.").await;
    let plans = planned(&bob).await;
    assert_eq!(
        plans.len(),
        1,
        "nothing planned; the model was told: {}",
        m.requests().into_iter().rev().find(|c| c.body["system"].to_string().contains(CHAT)).map(|c| c.text()).unwrap_or_default()
    );
    assert_eq!(plans[0]["plan"]["unless_reply"], true);
    let (_, v) = bob.get("/v1/open-work").await;
    let work = v["open_work"][0]["id"].as_str().unwrap_or_else(|| panic!("nothing open: {v}")).to_string();
    assert_eq!(plans[0]["plan"]["work"], work.as_str(), "the plan does not carry on the work");
    let (st, v) = bob.post(&format!("/v1/staged/{}", plans[0]["id"].as_str().unwrap()), json!({ "outcome": "sent" })).await;
    assert!(st.is_success() && v["approved"] == true, "{v}");

    // Wait for the kernel's initial scheduled poll to seed the baseline
    // (interactive reads no longer mutate watch state).
    eventually("initial scheduled poll seeded", Duration::from_secs(60), || async { (mail.calls_to("list_inbox").len() >= 2).then_some(()) }).await;
    mail.set_world("inbox", json!([{ "from": "Dana <dana@corp.example>", "subject": "Re: Q3 figures", "body": "Attached." }]));
    let first = eventually("the reply woke the work", Duration::from_secs(150), || {
        let woke = woke.clone();
        let work = work.clone();
        async move { woke.lock().unwrap().iter().find(|w| w.contains(WOKE) && w.contains(&work)).cloned() }
    })
    .await;
    assert!(first.contains(STOPPED), "the woken turn does not say its plan was stopped: {first}");
    assert!(planned(&bob).await.is_empty(), "the stopped plan is still on the person's list");
    assert_eq!(mail.effects("send"), 0, "a stopped plan went out");
}

/// A mail app whose inbox read fails while `down` is set.
fn failing_mail() -> mcp::Builder {
    let text = json!({ "type": "string" });
    FakeMcp::builder()
        .world("inbox", json!([]))
        .world("sent", json!([]))
        .world("down", json!(false))
        .tool("list_inbox", "List messages in the inbox.", json!({ "type": "object", "properties": {} }), |w, _, _| match w["down"].as_bool() {
            Some(true) => mcp::err("the mail server is not answering"),
            _ => mcp::ok(json!({ "messages": w["inbox"] })),
        })
        .tool("send", "Send an email.", json!({ "type": "object", "properties": { "to": text, "subject": text, "body": text } }), |w, a, _| {
            w["sent"].as_array_mut().unwrap().push(a.clone());
            mcp::ok(json!({ "status": "sent" }))
        })
}

/// A plan to Dana, unless she replies, is approved and its time comes while
/// every read of the inbox fails: it does not go. `after` is what the inbox
/// holds once it reads again.
async fn plan_over_a_failed_read(after: Value) -> (FakeMcp, TestServer, FakeModel) {
    let mail = failing_mail().start().await;
    let at = secs_from_now(25);
    let m = FakeModel::start(model(
        move |said, turn| match (said.contains("Remind Dana"), turn) {
            (true, 0) => tool("mail__list_inbox", json!({})),
            (true, 1) => tool(
                "plan_send",
                json!({
                    "tool": "mail__send",
                    "input": { "to": "dana@corp.example", "subject": "Q3 figures", "body": "A reminder about the Q3 figures." },
                    "at": at.clone(), "unless_reply": true,
                }),
            ),
            _ => Reply::Text("Planned.".into()),
        },
        Arc::new(Mutex::new(vec![])),
    ))
    .await;
    let spec = mail_spec(&mail).proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).watch_poll("mail", "list_inbox", "/messages", "subject", 1);
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send"))).await.is_success());
    // Wait for the initial scheduled poll to seed before taking the inbox down.
    eventually("initial scheduled poll seeded", Duration::from_secs(60), || async { (!mail.calls_to("list_inbox").is_empty()).then_some(()) }).await;
    chat(&alice, "Remind Dana about the Q3 figures unless she replies.").await;
    let plans = planned(&alice).await;
    assert_eq!(plans.len(), 1, "nothing planned");
    let (st, v) = alice.post(&format!("/v1/staged/{}", plans[0]["id"].as_str().unwrap()), json!({ "outcome": "sent", "scope": "once" })).await;
    assert!(st.is_success() && v["approved"] == true, "{v}");

    mail.set_world("down", json!(true));
    let before = mail.calls_to("list_inbox").len();
    // Past its time a poll reads, and reads again, and both fail.
    eventually("a poll failed", Duration::from_secs(150), || async { (mail.calls_to("list_inbox").len() >= before + 2).then_some(()) }).await;
    never("a plan went out on a read that failed", Duration::from_secs(40), || async { mail.effects("send") > 0 }).await;
    mail.set_world("inbox", after);
    mail.set_world("down", json!(false));
    (mail, app, m)
}

/// The reply came while the inbox could not be read: the plan never goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_behind_a_failed_read_still_stops_the_plan() {
    let reply = json!([{ "from": "Dana <dana@corp.example>", "subject": "Re: Q3 figures", "body": "Attached." }]);
    let (mail, app, _m) = plan_over_a_failed_read(reply).await;
    let alice = app.api("alice");
    eventually("the plan was stopped", Duration::from_secs(150), || {
        let alice = alice.clone();
        async move { planned(&alice).await.is_empty().then_some(()) }
    })
    .await;
    assert_eq!(mail.effects("send"), 0, "a plan went out though the reply came first");
}

/// Order 0a: an uncertified legacy watch feed cannot prove negative absence, so
/// even after inbox reads recover with no reply, the conditional plan stays
/// held and does not dispatch automatically.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_without_certified_negative_proof_stays_held_after_reads_recover() {
    let (mail, app, _m) = plan_over_a_failed_read(json!([])).await;
    let after_recovery = mail.calls_to("list_inbox").len();
    eventually("a recovery poll succeeded", Duration::from_secs(150), || async { (mail.calls_to("list_inbox").len() > after_recovery).then_some(()) }).await;
    never("an unsupported conditional plan dispatched without a certified proof", Duration::from_secs(20), || async { mail.effects("send") > 0 }).await;
    let alice = app.api("alice");
    let open = planned(&alice).await;
    assert_eq!(open.len(), 1, "conditional plan should remain visibly planned and open: {open:?}");
}

/// Revision 2 §1.1: unrelated reads on the same app (e.g. a calendar read or a
/// filtered inbox search) never satisfy a conditional send, while an
/// unconditional control planned on the same app still dispatches on time.
#[tokio::test(flavor = "multi_thread")]
async fn unrelated_reads_never_satisfy_conditional_send_while_unconditional_control_dispatches() {
    let mail = failing_mail()
        .tool("list_calendar", "List calendar events", json!({ "type": "object", "properties": {} }), |_, _, _| mcp::ok(json!({ "events": [{ "id": "ev1", "title": "Standup" }] })))
        .start()
        .await;
    let at = secs_from_now(20);
    let at_ctrl = secs_from_now(22);
    let m = FakeModel::start(model(
        move |said, turn| match (said.contains("Conditional and control"), turn) {
            (true, 0) => tool("mail__list_calendar", json!({})),
            (true, 1) => tool("mail__list_inbox", json!({ "q": "label:filtered" })),
            (true, 2) => tool(
                "plan_send",
                json!({
                    "tool": "mail__send",
                    "input": { "to": "dana@corp.example", "subject": "Conditional check", "body": "Only if no reply." },
                    "at": at.clone(), "unless_reply": true,
                }),
            ),
            (true, 3) => tool(
                "plan_send",
                json!({
                    "tool": "mail__send",
                    "input": { "to": "control@corp.example", "subject": "Unconditional control", "body": "Always sends." },
                    "at": at_ctrl.clone(), "unless_reply": false,
                }),
            ),
            _ => Reply::Text("Both planned.".into()),
        },
        Arc::new(Mutex::new(vec![])),
    ))
    .await;
    let spec = Spec::default()
        .app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("list_calendar", "read"), ("send", "irreversible")])
        .proactive(json!({ "on": true, "arrival_gather_minutes": 0 }))
        .watch_poll("mail", "list_inbox", "/messages", "subject", 1);
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send"))).await.is_success());

    chat(&alice, "Conditional and control sends.").await;
    let plans = planned(&alice).await;
    assert_eq!(plans.len(), 2, "expected conditional + unconditional plans: {plans:?}");
    for p in &plans {
        let (st, v) = alice.post(&format!("/v1/staged/{}", p["id"].as_str().unwrap()), json!({ "outcome": "sent", "scope": "once" })).await;
        assert!(st.is_success() && v["approved"] == true, "{v}");
    }

    // Unconditional control dispatches cleanly once due.
    eventually("unconditional control dispatched", Duration::from_secs(90), || async { (mail.effects("send") == 1).then_some(()) }).await;
    // Conditional send stays held with zero additional outbound calls even as calendar & filtered reads occurred.
    never("conditional send dispatched on unrelated/uncertified reads", Duration::from_secs(20), || async { mail.effects("send") > 1 }).await;
    assert!(mail.world()["sent"].to_string().contains("control@corp.example"), "expected unconditional control send: {}", mail.world()["sent"]);
    assert!(!mail.world()["sent"].to_string().contains("dana@corp.example"), "conditional send must not have dispatched: {}", mail.world()["sent"]);
    let remaining = planned(&alice).await;
    assert_eq!(remaining.len(), 1, "conditional plan must remain open: {remaining:?}");
    assert_eq!(remaining[0]["plan"]["unless_reply"], true);
}
