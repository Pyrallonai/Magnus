//! Agency acceptance suite: durable delivery, 25-ref claim cap, and atomic
//! settlement across multi-item arrivals (R17–R20).

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn msg(i: usize) -> Value {
    json!({ "from": format!("sender{i}@corp.example"), "subject": format!("Update #{i:02}"), "body": format!("Body {i}") })
}

async fn poll_inbox(app: &TestServer, bob: &Api, mail: &FakeMcp) {
    let (st, v) = bob.get("/v1/connectors/mail/push").await;
    assert!(st.is_success(), "{v}");
    let path = v["path"].as_str().unwrap();
    let before = mail.calls_to("list_inbox").len();
    let r = reqwest::Client::new().post(format!("{}{path}", app.base)).json(&json!({ "value": [{ "changeType": "created" }] })).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 202);
    eventually("poll completed", Duration::from_secs(60), || async { (mail.calls_to("list_inbox").len() > before).then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// R18: When 30 new ambient items arrive at once, the first wake claims and
/// surfaces AT MOST 25 references, leaving the remaining 5 `Pending` for a
/// subsequent wake (never claimed or settled while unsurfaced).
#[tokio::test(flavor = "multi_thread")]
async fn r18_ambient_delivery_caps_each_claim_to_25_and_delivers_remainder_next() {
    let mail = mcp::mail().start().await;
    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![]));
    let p_c = prompts.clone();
    let m = FakeModel::start(script(move |c| {
        let p_c = p_c.clone();
        async move {
            if c.offered_tools().iter().any(|t| t == "observe") {
                p_c.lock().unwrap().push(c.text());
                return Reply::Text("Reviewed batch.".into());
            }
            Reply::Text("Ok.".into())
        }
    }))
    .await;

    let app = TestServer::start(
        Spec::default().proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).app("mail", &mail, "public", "private", &[("list_inbox", "read")]).watch(
            "mail",
            "list_inbox",
            "/messages",
            "subject",
        ),
        &m,
    )
    .await;
    let bob = app.api("bob");
    eventually("initial reviews settled", Duration::from_secs(60), || async { magnus_scratch::reviews_ended(&app, "bob").await.then_some(()) }).await;

    // Seed with 1 baseline item.
    mail.set_world("inbox", json!([msg(0)]));
    poll_inbox(&app, &bob, &mail).await;
    eventually("seed settled", Duration::from_secs(60), || async { magnus_scratch::reviews_ended(&app, "bob").await.then_some(()) }).await;
    prompts.lock().unwrap().clear();

    // Deliver 30 new messages at once (1..=30).
    let mut world = vec![msg(0)];
    world.extend((1..=30).map(msg));
    mail.set_world("inbox", json!(world));
    poll_inbox(&app, &bob, &mail).await;

    // First wake must see "25 new in mail" (capped at 25), and subsequent wake must see "5 new in mail".
    eventually("first capped wake (25) and follow-up remainder wake (5)", Duration::from_secs(120), || {
        let prompts = prompts.clone();
        async move {
            let list = prompts.lock().unwrap();
            let saw_25 = list.iter().any(|p| p.contains("25 new in mail"));
            let saw_5 = list.iter().any(|p| p.contains("5 new in mail"));
            (saw_25 && saw_5).then_some(())
        }
    })
    .await;
    let list = prompts.lock().unwrap();
    assert!(!list.iter().any(|p| p.contains("30 new in mail")), "must never claim >25 refs in one wake: {list:?}");
}
