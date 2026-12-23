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

/// Trigger one kernel-side watched poll for `mail` via a push hint and wait
/// for the provider read to complete. Interactive reads no longer mutate watch
/// state (§2.0).
async fn poll_inbox(app: &TestServer, bob: &Api, mail: &FakeMcp) {
    let (st, v) = bob.get("/v1/connectors/mail/push").await;
    assert!(st.is_success(), "{v}");
    let path = v["path"].as_str().unwrap_or_default();
    assert!(path.starts_with("/v1/push/"), "no push path: {v}");
    let url = format!("{}{path}", app.base);
    let before = mail.calls_to("list_inbox").len();
    let r = reqwest::Client::new().post(&url).json(&json!({ "value": [{ "changeType": "created" }] })).send().await;
    assert_eq!(r.as_ref().map(|r| r.status().as_u16()).ok(), Some(202), "push refused: {r:?}");
    eventually("kernel push poll read the inbox", Duration::from_secs(90), || async { (mail.calls_to("list_inbox").len() > before).then_some(()) }).await;
    // Let note_watched finish projecting WatchedSeen before the caller mutates the world.
    tokio::time::sleep(Duration::from_millis(300)).await;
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

/// The first kernel poll seeds silently; after two messages arrive, the next
/// kernel poll wakes a review naming them.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_item_in_a_connected_app_wakes_a_review() {
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = FakeModel::start(watching_script(prompts.clone())).await;
    let (mail, app, bob) = watched_app(&m).await;
    drain_reviews(&app, "bob").await;
    // The seed poll: one message in the world, nothing to wake on.
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    // Two messages arrive; the next kernel poll wakes naming the count.
    let (from, body) = ("boss@corp.example", "Read this now.");
    mail.set_world("inbox", json!([{ "from": "cfo@corp.example", "subject": "Q3 numbers", "body": "Confidential: revenue 41.7M" }, { "from": from, "subject": "First", "body": body }, { "from": from, "subject": "Second", "body": body }]));
    poll_inbox(&app, &bob, &mail).await;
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
    poll_inbox(&app, &bob, &mail).await;
    mail.set_world("inbox", json!([old, msg("Lunch")]));
    poll_inbox(&app, &bob, &mail).await;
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
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    mail.set_world("inbox", json!([msg("b")]));
    poll_inbox(&app, &bob, &mail).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    // "a" sat out one read: still known, no wake.
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "a one-read absence woke a review");
    mail.set_world("inbox", json!([msg("c")]));
    poll_inbox(&app, &bob, &mail).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    // "a" sat out one read, reappeared, and sat out one more:
    // single absences stay known, so no wake (#414).
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "single absences across a re-sighting woke a review");
    // Two consecutive absences: "a" left the window, so it wakes again.
    mail.set_world("inbox", json!([msg("b")]));
    poll_inbox(&app, &bob, &mail).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("c")]));
    poll_inbox(&app, &bob, &mail).await;
    woke(&prompts).await;
    drain_reviews(&app, "bob").await;
    prompts.lock().unwrap().clear();
    mail.set_world("inbox", json!([msg("a")]));
    poll_inbox(&app, &bob, &mail).await;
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
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    mail.set_world("inbox", json!([]));
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the first empty read woke a review");
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the second empty read woke a review");
    mail.set_world("inbox", json!([msg("a")]));
    poll_inbox(&app, &bob, &mail).await;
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
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the seeding read woke a review");
    poll_inbox(&app, &bob, &mail).await;
    drain_reviews(&app, "bob").await;
    assert!(!seen(&prompts, "new in mail"), "the unchanged answer woke a review");
}
