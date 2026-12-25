//! Identity and authority boundary (Revision 2 §2): every model call where
//! Magnus speaks carries the minimal verbatim identity and single immutable
//! authority declaration, and the instructions version logged with each call
//! is the hash of the exact system prompt sent.

use magnus_invariants::*;
use serde_json::{json, Value};
use sha2::Digest;

const IDENTITY: &str = "You are Magnus, an autonomous digital worker.";
const AUTHORITY: &str = "Authenticated principals give assignments within their scope.";

fn system(c: &Conversation) -> String {
    magnus_scratch::system_of(c)
}

/// The hash the log gives a prompt (`name@hash`).
fn hash(s: &str) -> String {
    format!("{:x}", sha2::Sha256::digest(s.as_bytes()))[..12].to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn magnus_speaks_with_minimal_identity_and_authority_on_every_call_and_the_log_says_which() {
    let s = script(|c| async move {
        if system(&c).starts_with(IDENTITY) {
            return Reply::Text("Handled.".into());
        }
        fail("missing identity")
    });
    let model = FakeModel::start(s).await;
    let app = TestServer::start(Spec::default(), &model).await;
    let alice = app.api("alice");

    let (st, v) = alice.post("/v1/chat", json!({ "text": "Hi" })).await;
    assert_eq!(st, 201, "{v}");
    alice.wait_status(v["task_id"].as_str().unwrap(), &["completed"]).await;
    let task = alice.submit("Look something up.").await;
    alice.wait_status(&task, &["completed"]).await;

    let all = model.requests();
    let speaking: Vec<String> = all.iter().map(system).filter(|s| s.starts_with(IDENTITY)).collect();
    assert!(speaking.len() >= 2, "expected chat and task calls: {speaking:?}");
    for s in &speaking {
        assert!(s.contains(IDENTITY) && s.contains(AUTHORITY), "missing identity or authority: {s}");
        assert!(!s.contains("chief of staff"), "superseded persona leaked: {s}");
    }

    let sent: Vec<String> = speaking.iter().map(|s| hash(s)).collect();
    let db = app.db.admin().await;
    let logged: Vec<Value> = db.query("SELECT body FROM public.events WHERE kind = 'model_call'", &[]).await.unwrap().iter().map(|r| r.get(0)).collect();
    let named: Vec<&str> = logged.iter().filter_map(|b| b["context"]["instructions"].as_str()).collect();
    assert!(!named.is_empty() && named.len() == logged.len(), "{logged:?}");
    for n in &named {
        let (_, h) = n.split_once('@').unwrap();
        assert!(sent.iter().any(|s| s == h), "{n} is not the hash of a prompt Magnus was sent ({sent:?})");
    }
}
