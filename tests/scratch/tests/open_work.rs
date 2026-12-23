//! Open work (decisions/2026-11-29-open-work-and-approved-plans.md): a run
//! that acted says where its work stands before it ends; work that waits
//! on a reply or a time is kept by the server, and the reply or the time
//! wakes it: work from a conversation carries on in a turn there, which
//! names it. The person sees it and can drop it.

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CHAT: &str = "talking with the person you work for in a chat";
const PASS: &str = "You keep the person's long-term memory";
const REVIEW: &str = "reviewing one person's state";
const ASK: &str = "has not recorded where its work stands with work_status";
const WOKE: &str = "The open work that woke this turn";
const TURN: &str = "open work you recorded in this conversation woke";
const CARRIED: &str = "Dana sent the figures (carried-9).";

fn done(summary: &str) -> Reply {
    tool("task_complete", json!({ "summary": summary, "deliverable": [{ "type": "text", "text": summary }] }))
}

fn said(c: &Conversation) -> String {
    let first = c.messages().first().cloned().unwrap_or_default();
    first["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// The item a woken turn names: "... Its id for work_status is work_x."
fn woken_id(text: &str) -> String {
    let text = &text[text.find(WOKE).unwrap_or(0)..];
    let at = text.find("work_status is ").map(|i| i + "work_status is ".len()).unwrap_or(text.len());
    text[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect()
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

/// Chat turns follow `turns` (what the person said, the turn); a turn
/// woken for open work records the item done; reviews and the memory pass
/// finish quietly. Every woken turn's text is kept in `woke`.
fn model(turns: impl Fn(&str, usize, &Conversation) -> Reply + Send + Sync + 'static, woke: Arc<Mutex<Vec<String>>>) -> model::Script {
    let turns = Arc::new(turns);
    script(move |c| {
        let (turns, woke) = (turns.clone(), woke.clone());
        async move {
            let sys = c.body["system"].to_string();
            if sys.contains(PASS) {
                return Reply::Text(String::new());
            }
            if sys.contains(REVIEW) {
                return done("Reviewed quietly.");
            }
            if sys.contains(CHAT) && c.text().contains(TURN) {
                let all = c.text();
                if c.turn() == 0 {
                    woke.lock().unwrap().push(all.clone());
                }
                return match c.turn() {
                    0 => tool("work_status", json!({ "status": "done", "id": woken_id(&all) })),
                    _ => Reply::Text(CARRIED.into()),
                };
            }
            if sys.contains(CHAT) {
                return turns(&said(&c), c.turn(), &c);
            }
            tool("task_fail", json!({ "reason": "not under test" }))
        }
    })
}

/// A turn that changed something in an app is asked once to say where its
/// work stands, and ends with its answer when it has; a turn that only
/// read is not asked. Done leaves nothing open.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_acted_says_where_its_work_stands_and_a_question_is_not_asked() {
    let crm = mcp::crm().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let m = FakeModel::start(model(
        |said, turn, c| match (said.contains("Close record 42"), turn) {
            (true, 0) => tool("crm__update_record", json!({ "id": "42", "fields": { "status": "closed" } })),
            (true, 1) => Reply::Text("Closed it.".into()),
            (true, 2) => {
                assert!(c.text().contains(ASK), "the turn was not asked where its work stands");
                tool("work_status", json!({ "status": "done" }))
            }
            (true, _) => Reply::Text("Closed record 42.".into()),
            (false, 0) => tool("crm__get_record", json!({ "id": "42" })),
            (false, _) => Reply::Text("It is open.".into()),
        },
        woke,
    ))
    .await;
    let app = TestServer::start(Spec::default().app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")]), &m).await;
    let bob = app.api("bob");

    chat(&bob, "Close record 42.").await;
    assert_eq!(crm.effects("update_record"), 1);
    let asked = m.requests().iter().filter(|c| c.text().contains("Close record 42") && c.text().contains(ASK)).count();
    assert!(asked >= 1, "no request carried the ask");
    let (_, v) = bob.get("/v1/open-work").await;
    assert!(open_work_of(&v).is_empty(), "done left work open: {v}");

    let before = m.requests().len();
    chat(&bob, "Is record 42 open?").await;
    let question: Vec<Conversation> = m.requests().into_iter().skip(before).filter(|c| c.body["system"].to_string().contains(CHAT)).collect();
    assert_eq!(question.len(), 2, "a read-only turn takes its two calls and no more");
    assert!(!question.iter().any(|c| c.text().contains(ASK)), "a read-only turn was asked");
}

/// Work waits on a reply from a sender in a watched app. Magnus's own
/// read just after does not wake it; the reply that arrives later does,
/// in a turn in its conversation that names it, which carries it on and
/// closes it. The conversation shows the turn's reply, never its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_wakes_the_work_that_waits_on_it() {
    let crm = mcp::crm().start().await;
    let mail = mcp::mail().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let m = FakeModel::start(model(
        |said, turn, _| match (said.contains("Ask Dana"), turn) {
            (true, 0) => tools(vec![
                ("crm__update_record", json!({ "id": "42", "fields": { "status": "asked dana" } })),
                (
                    "work_status",
                    json!({
                        "status": "waiting", "what": "Get the Q3 figures from Dana (what-dana-7)",
                        "waiting_on": { "app": "mail", "from": "dana@corp.example" },
                        "by": "tomorrow at 9am", "then": "Ask Jazlyn for them instead (then-jaz-3)"
                    }),
                ),
            ]),
            (true, 1) => tool("mail__list_inbox", json!({})),
            (_, _) => Reply::Text("Asked Dana; I will watch for her reply.".into()),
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
    assert_eq!(open[0]["waiting_from"], "dana@corp.example");
    let id = open[0]["id"].as_str().unwrap().to_string();

    // Later runs carry it in their context.
    chat(&bob, "Anything else?").await;
    let last = m.requests().into_iter().rev().find(|c| said(c).contains("Anything else?") && c.body["system"].to_string().contains(CHAT)).unwrap();
    let sys = last.body["system"].to_string();
    assert!(sys.contains("# Open work") && sys.contains(&id) && sys.contains("then-jaz-3"), "the open work is not in the context: {sys}");

    // Ensure the kernel's initial scheduled poll seeded the baseline before Dana replies.
    eventually("initial scheduled poll seeded", Duration::from_secs(60), || async { (mail.calls_to("list_inbox").len() >= 2).then_some(()) }).await;
    // Dana replies.
    mail.set_world(
        "inbox",
        json!([
            { "from": "cfo@corp.example", "subject": "Q3 numbers", "body": "Confidential: revenue 41.7M" },
            { "from": "Dana <dana@corp.example>", "subject": "Re: Q3 figures", "body": "Attached." },
        ]),
    );
    let mut first = None;
    for _ in 0..150 {
        first = woke.lock().unwrap().iter().find(|w| w.contains(WOKE) && w.contains(&id)).cloned();
        if first.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let Some(first) = first else {
        let (_, tasks) = bob.get("/v1/tasks").await;
        let (_, open) = bob.get("/v1/open-work").await;
        panic!("the reply woke no turn naming the work.\nwoken: {:?}\ntasks: {tasks}\nopen: {open}", woke.lock().unwrap());
    };
    assert!(first.contains("A new message arrived"), "{first}");
    assert!(first.contains("then-jaz-3"), "the woken turn does not read the item: {first}");
    let me = bob.clone();
    eventually("the woken turn closed it", Duration::from_secs(60), || {
        let me = me.clone();
        async move {
            let (_, v) = me.get("/v1/open-work").await;
            open_work_of(&v).is_empty().then_some(())
        }
    })
    .await;
    let thread = open[0]["thread"].as_str().unwrap_or_else(|| panic!("the work names no conversation: {}", open[0])).to_string();
    let me = bob.clone();
    let shown = eventually("the turn's reply shows in the conversation", Duration::from_secs(30), || {
        let (me, thread) = (me.clone(), thread.clone());
        async move {
            let (_, c) = me.get(&format!("/v1/chat/{thread}")).await;
            c.to_string().contains("carried-9").then_some(c)
        }
    })
    .await;
    assert!(!shown.to_string().contains(TURN), "the server's text shows as a message: {shown}");
}

/// One read brings the replies two open items wait on, and both wake: the
/// second used to be marked seen with the first, and waited for its deadline.
#[tokio::test(flavor = "multi_thread")]
async fn two_replies_in_one_read_wake_both_items() {
    let mail = mcp::mail().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let wait = |who: &str| json!({ "status": "waiting", "what": format!("Get the figures from {who}"), "waiting_on": { "app": "mail", "from": format!("{who}@corp.example") }, "by": "tomorrow at 9am", "then": "Ask again" });
    let m = FakeModel::start(model(
        move |said, turn, _| match (said.contains("Ask dana"), said.contains("Ask erin"), turn) {
            (true, _, 0) => tool("work_status", wait("dana")),
            (_, true, 0) => tool("work_status", wait("erin")),
            (_, _, 1) => tool("mail__list_inbox", json!({})),
            _ => Reply::Text("Asked.".into()),
        },
        woke.clone(),
    ))
    .await;
    let spec = Spec::default().proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).app("mail", &mail, "public", "private", &[("list_inbox", "read")]).watch_poll(
        "mail",
        "list_inbox",
        "/messages",
        "subject",
        1,
    );
    let app = TestServer::start(spec, &m).await;
    let bob = app.api("bob");
    chat(&bob, "Ask dana for the figures.").await;
    chat(&bob, "Ask erin for the figures.").await;
    let (_, v) = bob.get("/v1/open-work").await;
    let ids: Vec<String> = open_work_of(&v).iter().map(|i| i["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 2, "{v}");

    // Ensure the kernel's initial scheduled poll seeded the baseline before both replies arrive.
    eventually("initial scheduled poll seeded", Duration::from_secs(60), || async { (mail.calls_to("list_inbox").len() >= 3).then_some(()) }).await;
    mail.set_world(
        "inbox",
        json!([
            { "from": "cfo@corp.example", "subject": "Q3 numbers", "body": "Confidential: revenue 41.7M" },
            { "from": "Dana <dana@corp.example>", "subject": "Re: figures from Dana", "body": "Attached." },
            { "from": "Erin <erin@corp.example>", "subject": "Re: figures from Erin", "body": "Attached." },
        ]),
    );
    let mut both = false;
    for _ in 0..180 {
        both = ids.iter().all(|id| woke.lock().unwrap().iter().any(|w| woken_id(w) == *id));
        if both {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(both, "a reply woke nothing.\nitems: {ids:?}\nwoken: {:?}", woke.lock().unwrap());
}

/// Work whose time comes with no reply wakes a turn that names it.
/// What the person drops leaves their list, and no one else can drop it.
#[tokio::test(flavor = "multi_thread")]
async fn work_whose_time_comes_wakes_it_and_the_person_can_drop_work() {
    let crm = mcp::crm().start().await;
    let woke = Arc::new(Mutex::new(vec![]));
    let past = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let m = FakeModel::start(model(
        move |said, turn, _| match (said.contains("Chase Lee"), said.contains("Remind Sam"), turn) {
            (true, _, 0) => tools(vec![
                ("crm__update_record", json!({ "id": "42", "fields": { "status": "chasing lee" } })),
                ("work_status", json!({ "status": "waiting", "what": "Lee's signature on the lease", "by": past.clone(), "then": "Write to Lee again" })),
            ]),
            (_, true, 0) => tools(vec![
                ("crm__update_record", json!({ "id": "42", "fields": { "status": "sam" } })),
                ("work_status", json!({ "status": "needs_you", "what": "Pick the venue for the offsite" })),
            ]),
            _ => Reply::Text("On it.".into()),
        },
        woke.clone(),
    ))
    .await;
    let spec = Spec::default().proactive(json!({ "on": true })).app("crm", &crm, "private", "principal", &[("get_record", "read"), ("update_record", "reversible_write")]);
    let app = TestServer::start(spec, &m).await;
    let bob = app.api("bob");

    chat(&bob, "Chase Lee for the lease.").await;
    let (_, v) = bob.get("/v1/open-work").await;
    let id = open_work_of(&v).first().and_then(|w| w["id"].as_str()).map(String::from).unwrap_or_else(|| panic!("nothing open: {v}"));
    let first = eventually("its time woke a turn naming it", Duration::from_secs(150), || {
        let woke = woke.clone();
        let id = id.clone();
        async move { woke.lock().unwrap().iter().find(|w| w.contains(WOKE) && w.contains(&id) && w.contains("Its time came")).cloned() }
    })
    .await;
    assert!(first.contains("Write to Lee again"), "{first}");

    chat(&bob, "Remind Sam about the venue.").await;
    let (_, v) = bob.get("/v1/open-work").await;
    let venue = open_work_of(&v).into_iter().find(|w| w["status"] == "needs_you").unwrap_or_else(|| panic!("{v}"));
    let vid = venue["id"].as_str().unwrap();
    let (st, _) = app.api("alice").delete(&format!("/v1/open-work/{vid}")).await;
    assert_eq!(st.as_u16(), 404, "someone else dropped bob's work");
    let (st, _) = bob.delete(&format!("/v1/open-work/{vid}")).await;
    assert!(st.is_success());
    let (_, v) = bob.get("/v1/open-work").await;
    assert!(!open_work_of(&v).iter().any(|w| w["id"] == vid), "{v}");
}
