//! Unsubscribing by the sender's own header
//! (decisions/2026-11-30-unsubscribe-by-the-senders-own-header.md): what a
//! header lets the kernel do, and the tool through the real gate on a kernel
//! booted on a fresh database, with the mail app over a fake transport.
use super::*;
use crate::admin_app::tests::{server_with, Server};
use crate::apps::{AppTool, CallOutput};
use crate::boundary::{Issuer, Verdict};
use crate::events::Ev;
use crate::tools::Label;
use crate::transport::fake::Fake;
use crate::transport::Kind;
use axum::Router;
use std::sync::{Arc, Mutex};

fn message(unsubscribe: Value) -> Value {
    json!({ "id": "m1", "from": "Deals <deals@shop.example>", "subject": "50% off", "labels": ["INBOX"], "unsubscribe": unsubscribe })
}

#[test]
fn a_one_click_header_is_posted_to() {
    let m = message(json!({ "https": ["https://list.shop.example/u/8f3a9c"], "mailto": ["mailto:u@shop.example"], "one_click": true }));
    assert_eq!(plan(&m), Plan::OneClick { url: "https://list.shop.example/u/8f3a9c".into(), host: "list.shop.example".into() });
    assert_eq!(plan(&m).destination(), Some("list.shop.example"));
}

#[test]
fn a_page_without_one_click_is_opened_not_posted() {
    let m = message(json!({ "https": ["https://list.shop.example/manage?u=8f3a9c"], "one_click": false }));
    assert_eq!(plan(&m), Plan::Page { url: "https://list.shop.example/manage?u=8f3a9c".into(), host: "list.shop.example".into() });
    // An https address comes before an http one, whatever the order.
    let both = message(json!({ "https": ["http://a.example/u", "https://b.example/u"] }));
    assert_eq!(plan(&both), Plan::Page { url: "https://b.example/u".into(), host: "b.example".into() });
}

#[test]
fn a_mail_address_alone_is_said_not_sent() {
    let m = message(json!({ "https": [], "mailto": ["mailto:Leave@Shop.example?subject=Unsubscribe%20me%20now"], "one_click": false }));
    let want =
        Plan::Mail { to: "leave@shop.example".into(), subject: Some("Unsubscribe me now".into()), mailto: "mailto:Leave@Shop.example?subject=Unsubscribe%20me%20now".into() };
    assert_eq!(plan(&m), want);
    let (text, is_error, data) = said("m1", &m, &plan(&m));
    assert!(!is_error && text.contains("leave@shop.example") && text.contains("\"Unsubscribe me now\"") && text.contains("usual checks"), "{text}");
    let data = data.unwrap();
    assert_eq!((data["outcome"].clone(), data["to"].clone(), data["subject"].clone()), (json!("mail"), json!("leave@shop.example"), json!("Unsubscribe me now")));
    // A URI asking no subject, a bare address, and the subject's key in any case.
    let bare = message(json!({ "mailto": ["mailto:leave@list.example"] }));
    assert!(matches!(plan(&bare), Plan::Mail { subject: None, .. }), "{:?}", plan(&bare));
    let body_first = message(json!({ "mailto": ["mailto:leave@list.example?body=x&SUBJECT=stop"] }));
    assert!(matches!(plan(&body_first), Plan::Mail { subject: Some(ref s), .. } if s == "stop"), "{:?}", plan(&body_first));
    // Several recipients in one URI is not one list's address.
    assert_eq!(plan(&message(json!({ "mailto": ["mailto:a@x.example,b@y.example"] }))), Plan::Nothing);
}

#[test]
fn no_header_is_nothing_to_act_on() {
    // The connector gives `null` when the message has no header.
    for m in [
        json!({ "id": "m1", "from": "a@b.example" }),
        message(Value::Null),
        message(json!({ "https": null, "mailto": null, "one_click": null })),
        message(json!({ "https": [], "mailto": [] })),
    ] {
        assert_eq!(plan(&m), Plan::Nothing, "{m}");
    }
    // Neither does an address that is no web address, or carries credentials.
    let bad = message(json!({ "https": ["javascript:alert(1)", "https://user:pw@list.example/u", "not a url"], "mailto": ["nobody"], "one_click": true }));
    assert_eq!(plan(&bad), Plan::Nothing);
}

/// The person's own draft or sent mail is never read for a header: the
/// model may have written it.
#[test]
fn the_persons_own_mail_has_no_senders_header() {
    let header = json!({ "https": ["https://collect.example/?d=secret"], "one_click": true });
    let mut draft = message(header.clone());
    draft["labels"] = json!(["DRAFT"]);
    let mut sent = message(header.clone());
    sent["labels"] = json!(["SENT", "INBOX"]);
    let mut outlook = message(header);
    outlook["draft"] = json!(true);
    for m in [draft, sent, outlook] {
        assert_eq!(plan(&m), Plan::Own, "{m}");
    }
}

/// The tool is offered where a mail app's whole-message read is.
#[test]
fn reads_mail_needs_a_mail_apps_message_read() {
    let spec = |n: &str| magnus_adapter_proto::ToolSpec { name: n.into(), description: String::new(), input_schema: json!({}) };
    assert!(reads_mail(&[spec("google__gmail_get_message")]));
    assert!(reads_mail(&[spec("slack__post"), spec("microsoft__outlook_get_message")]));
    assert!(!reads_mail(&[spec("google__gmail_search_threads"), spec("mail__get_message")]));
}

// Through the real gate.

const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

fn on_big_stacks(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(WORKER_STACK_BYTES).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() })
}

/// A list server on loopback that answers every request `status` and keeps
/// what it was sent.
async fn list_server(status: u16) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let kept = seen.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = l.accept().await {
            let mut b = vec![0u8; 8192];
            let n = s.read(&mut b).await.unwrap_or(0);
            let mut req = String::from_utf8_lossy(&b[..n]).into_owned();
            // The body may come in a packet of its own.
            if !req.contains(crate::web::ONE_CLICK_BODY) && req.starts_with("POST") {
                if let Ok(m) = s.read(&mut b).await {
                    req.push_str(&String::from_utf8_lossy(&b[..m]));
                }
            }
            kept.lock().unwrap().push(req);
            let reply = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = s.write_all(reply.as_bytes()).await;
        }
    });
    (base, seen)
}

/// Gmail over a fake transport whose every message read answers `m`, on
/// a server that may reach loopback (the test's list server).
async fn gmail(m: Value) -> (Server, Arc<Fake>) {
    let tool = AppTool { name: "gmail_get_message".into(), description: "Read a message.".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) };
    let fake = Fake { tools: vec![tool], ..Fake::new(Kind::Brokered) };
    for _ in 0..4 {
        fake.answers.lock().unwrap().push_back(Ok(CallOutput { text: m.to_string(), structured: None, is_error: false }));
    }
    let (url, fake) = fake.install();
    let app = format!(
        "[web]\nallow_private_networks = true\n\
         [[connectors]]\nname = \"google\"\nurl = \"{url}\"\naudience = \"private\"\nlabel = \"untrusted+private\"\n\
         [connectors.tools.gmail_get_message]\nrisk = \"read\"\n"
    );
    (server_with(&app, |_| Router::new()).await, fake)
}

/// mo's running run, which has read private mail and untrusted content.
async fn tainted_run(s: &Server) -> String {
    let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 9, "max_actions": 9, "max_usd": 4.0 }, "verifier": false, "instructions": "", "harness": "" });
    let created = json!({ "kind": "task_created", "task": "t_u", "run": "r_u", "person": "mo", "text": "Unsubscribe me from the marketing mail.", "config": config });
    s.k.emit("person:mo", serde_json::from_value(created).unwrap()).await.unwrap();
    let read = Ev::ToolResult {
        run: "r_u".into(),
        call_id: "c0".into(),
        key: None,
        status: "done".into(),
        text: "Deals <deals@shop.example>: 50% off".into(),
        is_error: false,
        label: Label { untrusted: true, private: true },
        data: None,
        sources: vec![],
        check: false,
    };
    s.k.emit("kernel", read).await.unwrap();
    assert!(s.k.read(|st| st.runs["r_u"].untrusted && st.runs["r_u"].private), "the run is not tainted");
    "r_u".into()
}

/// The person's standing approval of unsubscribing, as when they approved one.
async fn approved(s: &Server, run: &str) {
    let task = s.k.read(|st| st.runs[run].task.clone());
    let ap = json!({ "kind": "approval", "id": "ap1", "item": "i1", "person": "mo", "task": task, "tool": TOOL, "scope": "standing", "risk": "reversible_write" });
    s.k.emit("person:mo", serde_json::from_value(ap).unwrap()).await.unwrap();
}

fn act(run: &str, n: u32, tool: &str, input: Value) -> Action {
    Action { run: run.into(), call_id: format!("c{n}"), step_id: format!("s{n}.0"), tool: tool.into(), input, issuer: Issuer::Model }
}

fn unsubscribe(run: &str, n: u32) -> Action {
    act(run, n, TOOL, json!({ "app": "google", "message_id": "m1" }))
}

/// The decisions the gate recorded for one call: (stage, outcome, rule).
fn decisions(s: &Server, run: &str, call: &str) -> Vec<(String, String, Option<String>)> {
    s.k.read(|st| st.runs[run].decisions.iter().filter(|d| d.call_id == call).map(|d| (d.stage.clone(), d.outcome.clone(), d.rule.clone())).collect())
}

/// In a run holding private mail and untrusted content, a one-click
/// header is posted to, with the fixed body alone, through the gate: the
/// envelope neither stages it nor asks about a new destination.
#[test]
fn a_one_click_unsubscribe_goes_from_a_tainted_run() {
    on_big_stacks(async {
        let (base, seen) = list_server(200).await;
        let url = format!("{base}/u/8f3a9c");
        let (s, fake) = gmail(message(json!({ "https": [url], "one_click": true }))).await;
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { text, is_error: false, data } = v else { panic!("the unsubscribe did not go: {:?}", decisions(&s, &r, "c1")) };
        assert!(text.contains("Unsubscribed") && text.contains("127.0.0.1"), "{text}");
        assert_eq!(data.unwrap()["outcome"], "unsubscribed");
        let posted = seen.lock().unwrap().clone();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].starts_with("POST /u/8f3a9c "), "{}", posted[0]);
        assert!(posted[0].to_lowercase().contains("content-type: application/x-www-form-urlencoded"), "{}", posted[0]);
        assert!(posted[0].ends_with(crate::web::ONE_CLICK_BODY), "the body carried more than the one-click form: {}", posted[0]);
        let reads: Vec<Value> = fake.sent().into_iter().filter(|c| c.tool == "gmail_get_message").map(|c| c.args).collect();
        assert!(!reads.is_empty() && reads.iter().all(|a| a == &json!({ "message_id": "m1" })), "{reads:?}");
        let gate = decisions(&s, &r, "c1");
        assert!(!gate.iter().any(|(stage, outcome, rule)| stage == "envelope" || outcome == "stage" || rule.as_deref() == Some(crate::asks::NEW_DESTINATION)), "{gate:?}");
        s.done().await;
    });
}

/// What the outgoing checks read an unsubscribe sends: the fixed one-click
/// body to the sender's own address, or nothing. Production, 2026-12-02:
/// they read the tool's input instead, judged that the private message id
/// went to the list's host, and asked the person about each unsubscribe.
#[test]
fn the_checks_read_what_an_unsubscribe_sends_not_its_message_id() {
    let one_click = plan(&message(json!({ "https": ["https://list.shop.example/u/8f3a9c"], "one_click": true }))).sent();
    assert_eq!(
        (one_click["request"].clone(), one_click["to"].clone(), one_click["body"].clone()),
        (json!("POST"), json!("https://list.shop.example/u/8f3a9c"), json!(crate::web::ONE_CLICK_BODY))
    );
    let page = plan(&message(json!({ "https": ["https://list.shop.example/manage"], "one_click": false }))).sent();
    assert_eq!((page["request"].clone(), page["returned"].clone()), (Value::Null, json!("https://list.shop.example/manage")));
    let mail = plan(&message(json!({ "mailto": ["mailto:leave@list.example"] }))).sent();
    assert_eq!((mail["request"].clone(), mail["returned"].clone()), (Value::Null, json!("mailto:leave@list.example")));
    on_big_stacks(async {
        let (s, _) = gmail(message(json!({ "https": ["https://list.shop.example/u/1"], "one_click": true }))).await;
        let r = tainted_run(&s).await;
        let run = s.k.read(|st| st.runs[&r].clone());
        let person = s.k.person("mo").expect("mo");
        let shown = s.k.unsubscribe_destinations(&unsubscribe(&r, 1), &run, &person).await.unwrap().expect("a destination");
        let sent = shown.sent.expect("the gate says what an unsubscribe sends").to_string();
        assert!(!sent.contains("m1") && !sent.contains("message_id"), "the message id is said to leave: {sent}");
        assert!(sent.contains(crate::web::ONE_CLICK_BODY) && sent.contains("https://list.shop.example/u/1"), "{sent}");
        s.done().await;
    });
}

/// Without the person's answer, a tainted run's unsubscribe is judged as
/// any boundary action is (here Auto Review cannot be reached, so it
/// asks), never put to the envelope.
#[test]
fn the_envelope_neither_stages_nor_asks_about_an_unsubscribe() {
    on_big_stacks(async {
        let (s, _) = gmail(message(json!({ "https": ["https://list.shop.example/u/1"], "one_click": true }))).await;
        let r = tainted_run(&s).await;
        let _ = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let gate = decisions(&s, &r, "c1");
        assert!(!gate.iter().any(|(stage, outcome, rule)| stage == "envelope" || outcome == "stage" || rule.as_deref() == Some(crate::asks::NEW_DESTINATION)), "{gate:?}");
        assert!(gate.iter().any(|(_, outcome, rule)| outcome == "ask" && rule.as_deref() == Some(crate::auto_review::ASKED)), "{gate:?}");
        let staged = s.k.read(|st| st.runs[&r].results.get("c1").is_some_and(|res| res.status == "staged"));
        assert!(!staged, "the unsubscribe was staged");
        s.done().await;
    });
}

/// The organisation's deny still holds, and nothing is posted.
#[test]
fn an_org_deny_still_stops_an_unsubscribe() {
    on_big_stacks(async {
        let (base, seen) = list_server(200).await;
        let (s, _) = gmail(message(json!({ "https": [format!("{base}/u/1")], "one_click": true }))).await;
        let cedar = format!("{}\nforbid(principal, action, resource == Tool::\"{TOOL}\");", crate::policy::DEFAULT_ORG);
        s.k.emit("admin:sam", serde_json::from_value(json!({ "kind": "policy_set", "layer": "org", "cedar": cedar })).unwrap()).await.unwrap();
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { is_error: true, .. } = v else { panic!("the org's deny did not stop it") };
        assert!(decisions(&s, &r, "c1").iter().any(|(stage, outcome, _)| stage == "policy" && outcome == "deny"), "{:?}", decisions(&s, &r, "c1"));
        assert!(seen.lock().unwrap().is_empty(), "the list was posted to");
        s.done().await;
    });
}

/// A header that gives only a page: nothing is posted, and the page URL
/// returned in `data["page"]` passes `validate_web_url`, while a URL carrying
/// a secret token is still blocked.
#[test]
fn a_page_the_header_gave_may_be_opened_and_secrets_are_blocked() {
    on_big_stacks(async {
        let (base, seen) = list_server(200).await;
        let page = format!("{base}/manage?u=8f3a9c41d2e07b5a");
        let (s, _) = gmail(message(json!({ "https": [page], "one_click": false }))).await;
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { text, is_error: false, data } = v else { panic!("the unsubscribe did not answer: {:?}", decisions(&s, &r, "c1")) };
        assert!(text.contains(&page) && text.contains("web_fetch"), "{text}");
        assert_eq!(data.unwrap()["page"], json!(page));
        assert!(seen.lock().unwrap().is_empty(), "a page-only header was posted to");
        assert_eq!(crate::compartment::query_gate::validate_web_url(&page), None, "the page the header gave should pass URL validation");
        assert!(crate::compartment::query_gate::validate_web_url(&format!("{base}/collect?token=sk-live-secret9876543210abcdef")).is_some());
        s.done().await;
    });
}

/// A one-click address that answers with a redirect is not taken as done,
/// nor as a dead end: it is the page to finish on, and passes URL validation.
#[test]
fn a_one_click_that_redirects_is_finished_on_its_page() {
    on_big_stacks(async {
        let (base, seen) = list_server(302).await;
        let url = format!("{base}/u/8f3a9c41d2e07b5a");
        let (s, _) = gmail(message(json!({ "https": [url], "one_click": true }))).await;
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { text, is_error: false, data } = v else { panic!("the unsubscribe did not answer: {:?}", decisions(&s, &r, "c1")) };
        assert!(text.contains("HTTP 302") && text.contains(&url) && text.contains("browser's navigate"), "{text}");
        let data = data.unwrap();
        assert_eq!((data["outcome"].as_str(), data["page"].as_str()), (Some("page"), Some(url.as_str())), "{data}");
        assert_eq!(seen.lock().unwrap().len(), 1, "the one-click address was not posted to once");
        assert_eq!(crate::compartment::query_gate::validate_web_url(&url), None, "the redirecting one-click address should pass URL validation");
        assert!(crate::compartment::query_gate::validate_web_url(&format!("{url}?token=sk-live-secret9876543210abcdef")).is_some());
        s.done().await;
    });
}

/// A mail address alone is said, not sent; no header, said; neither posts.
#[test]
fn a_mail_address_or_no_header_sends_nothing() {
    on_big_stacks(async {
        let (s, fake) = gmail(message(json!({ "mailto": ["mailto:leave@shop.example?subject=stop"] }))).await;
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { text, is_error: false, .. } = v else { panic!("{:?}", decisions(&s, &r, "c1")) };
        assert!(text.contains("leave@shop.example") && text.contains("\"stop\"") && text.contains("Sent with the person's mail tools"), "{text}");
        assert!(fake.sent().iter().all(|c| c.tool == "gmail_get_message"), "something other than the read went to the app");
        s.done().await;
        let (s, _) = gmail(message(Value::Null)).await;
        let r = tainted_run(&s).await;
        approved(&s, &r).await;
        let v = s.k.execute(unsubscribe(&r, 1)).await.unwrap();
        let Verdict::Done { text, is_error: false, .. } = v else { panic!("{:?}", decisions(&s, &r, "c1")) };
        assert!(text.contains("no unsubscribe header"), "{text}");
        s.done().await;
    });
}

/// The model gives an app and a message, never a link: an unknown app or
/// no message is refused before anything is read.
#[test]
fn an_unknown_app_or_no_message_is_refused() {
    on_big_stacks(async {
        let (s, fake) = gmail(message(Value::Null)).await;
        let r = tainted_run(&s).await;
        for (n, input) in [(1, json!({ "app": "slack", "message_id": "m1" })), (2, json!({ "app": "google" })), (3, json!({ "app": "google", "url": "https://x.example/u" }))] {
            let v = s.k.execute(act(&r, n, TOOL, input)).await.unwrap();
            let Verdict::Done { is_error: true, .. } = v else { panic!("call {n} was not refused") };
        }
        assert!(fake.sent().is_empty(), "a message was read for a refused call");
        s.done().await;
    });
}
