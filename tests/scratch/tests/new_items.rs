//! A new item in a connected app wakes a review for its person
//! (#369): watched reads diff their answers against what was last
//! seen, and new ids wake naming the count. The first sighting seeds
//! the baseline silently.

use magnus_invariants::model::Script;
use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REVIEW: &str = "reviewing one person's state";

fn done(summary: &str) -> Reply {
    tool("task_complete", json!({ "summary": summary, "deliverable": [{ "type": "text", "text": summary }] }))
}

async fn drain_reviews(app: &TestServer, who: &str) {
    eventually("all reviews settled", Duration::from_secs(60), || async move { magnus_scratch::reviews_ended(app, who).await.then_some(()) }).await;
}

fn seen(prompts: &Arc<Mutex<Vec<String>>>, needle: &str) -> bool {
    prompts.lock().unwrap().iter().any(|p| p.contains(needle))
}

fn watching_script(seen_prompts: Arc<Mutex<Vec<String>>>) -> Script {
    script(move |c| {
        let seen_prompts = seen_prompts.clone();
        async move {
            if c.body["system"].to_string().contains(REVIEW) {
                seen_prompts.lock().unwrap().push(c.text());
                return done("Reviewed quietly.");
            }
            if c.turn() == 0 {
                return tool("mail__list_inbox", json!({}));
            }
            // A chat turn's end wakes nothing (`end_wakes_review`), so the
            // only wakes are the new items': the read it made is what matters.
            Reply::Text("Checked the inbox.".into())
        }
    })
}

/// Bob asks in chat for the inbox, and the turn reads it. A turn, not a
/// task: a task's end wakes its own review, and nine of them spend the
/// hour's wakes (`MAX_WAKES_PER_HOUR`) before the last new item can.
async fn read_inbox(bob: &Api) {
    let (st, v) = bob.post("/v1/chat", json!({ "text": "Check the inbox." })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let turn = v["task_id"].as_str().unwrap().to_string();
    assert_eq!(bob.wait_settled(&turn).await["status"], "completed");
}

async fn watched_app(m: &FakeModel) -> (FakeMcp, TestServer, Api) {
    let mail = mcp::mail().start().await;
    let app = TestServer::start(
        Spec::default().proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).app("mail", &mail, "public", "private", &[("list_inbox", "read")]).watch(
            "mail",
            "list_inbox",
            "/messages",
            "subject",
        ),
        m,
    )
    .await;
    let bob = app.api("bob");
    (mail, app, bob)
}

fn msg(subject: &str) -> Value {
    json!({ "from": "boss@corp.example", "subject": subject, "body": "Read this now." })
}

/// The first read seeds silently; after two messages arrive, the next
/// read wakes a review naming them.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_item_in_a_connected_app_wakes_a_review() {
    let mail = mcp::mail().start().await;
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_prompts = prompts.clone();
    let m = FakeModel::start(script(move |c| {
        let seen_prompts = seen_prompts.clone();
        async move {
            if c.body["system"].to_string().contains(REVIEW) {
                seen_prompts.lock().unwrap().push(c.text());
                return done("Reviewed quietly.");
            }
            if c.turn() == 0 {
                return tool("mail__list_inbox", json!({}));
            }
            // Failing ends the task without a contract; the read it
            // made is what matters. The failure's own wake loses to
            // the item wake, which fires during the read above.
            tool("task_fail", json!({ "reason": "checked the inbox" }))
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
    drain_reviews(&app, "bob").await;
    // The seed read: one message in the world, nothing to wake on.
    let first = bob.submit("Check the inbox.").await;
    assert_eq!(bob.wait_settled(&first).await["status"], "failed");
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    // Two messages arrive; the next read wakes naming the count.
    let (from, body) = ("boss@corp.example", "Read this now.");
    mail.set_world("inbox", json!([{ "from": "cfo@corp.example", "subject": "Q3 numbers", "body": "Confidential: revenue 41.7M" }, { "from": from, "subject": "First", "body": body }, { "from": from, "subject": "Second", "body": body }]));
    let second = bob.submit("Check the inbox again.").await;
    assert_eq!(bob.wait_settled(&second).await["status"], "failed");
    eventually("a review naming the new mail", Duration::from_secs(60), || {
        let prompts = prompts.clone();
        async move { seen(&prompts, "2 new in mail").then_some(()) }
    })
    .await;
}

/// A new message is judged by its own words: an old newsletter still in the
/// inbox used to make one new message from a person pass for noise.
#[tokio::test(flavor = "multi_thread")]
async fn old_noise_in_the_inbox_does_not_hide_a_new_message() {
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = FakeModel::start(watching_script(prompts.clone())).await;
    let (mail, app, bob) = watched_app(&m).await;
    drain_reviews(&app, "bob").await;
    let old = json!({ "from": "newsletter@shop.example", "subject": "Spring sale", "body": "Click to unsubscribe" });
    mail.set_world("inbox", json!([old]));
    read_inbox(&bob).await;
    mail.set_world("inbox", json!([old, msg("Lunch")]));
    read_inbox(&bob).await;
    eventually("a review for the new message", Duration::from_secs(60), || {
        let prompts = prompts.clone();
        async move { seen(&prompts, "1 new in mail").then_some(()) }
    })
    .await;
}

/// The baseline is a window over reads, not an accumulation (#409,
/// #414): an item absent for one read stays known, but one gone for
/// two consecutive reads wakes again when it returns — even across
/// a re-sighting between the absences.
#[tokio::test(flavor = "multi_thread")]
async fn the_baseline_forgives_one_absence_but_not_two() {
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = FakeModel::start(watching_script(prompts.clone())).await;
    let (mail, app, bob) = watched_app(&m).await;
    drain_reviews(&app, "bob").await;
    async fn woke(prompts: &Arc<Mutex<Vec<String>>>) {
        eventually("a review naming the new mail", Duration::from_secs(60), || {
            let prompts = prompts.clone();
            async move { seen(&prompts, "1 new in mail").then_some(()) }
        })
        .await;
    }
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    mail.set_world("inbox", json!([msg("b")]));
    read_inbox(&bob).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    // "a" sat out one read: still known, no wake.
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "a one-read absence woke a review");
    mail.set_world("inbox", json!([msg("c")]));
    read_inbox(&bob).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    // "a" sat out one read, reappeared, and sat out one more:
    // single absences stay known, so no wake (#414).
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "single absences across a re-sighting woke a review");
    // Two consecutive absences: "a" left the window, so it wakes again.
    mail.set_world("inbox", json!([msg("b")]));
    read_inbox(&bob).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("c")]));
    read_inbox(&bob).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    woke(&prompts).await;
}

/// Empty answers count as reads too (#414): after two of them, a
/// returning item wakes.
#[tokio::test(flavor = "multi_thread")]
async fn two_empty_reads_forget_then_reappearance_wakes() {
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = FakeModel::start(watching_script(prompts.clone())).await;
    let (mail, app, bob) = watched_app(&m).await;
    drain_reviews(&app, "bob").await;
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    mail.set_world("inbox", json!([]));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the first empty read woke a review");
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the second empty read woke a review");
    mail.set_world("inbox", json!([msg("a")]));
    read_inbox(&bob).await;
    eventually("a review naming the returned mail", Duration::from_secs(60), || {
        let prompts = prompts.clone();
        async move { seen(&prompts, "1 new in mail").then_some(()) }
    })
    .await;
}

/// No cap on the baseline (#409): a large answer repeated wakes
/// nothing, however many ids it holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_unchanged_answer_never_wakes() {
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = FakeModel::start(watching_script(prompts.clone())).await;
    let (mail, app, bob) = watched_app(&m).await;
    drain_reviews(&app, "bob").await;
    let world: Vec<Value> = (0..5100).map(|i| msg(&format!("msg-{i}"))).collect();
    mail.set_world("inbox", json!(world));
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    read_inbox(&bob).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the unchanged answer woke a review");
}
