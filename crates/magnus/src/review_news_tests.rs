//! A review tells the person news once (`review_news`).

use crate::admin_app::tests::server_with;
use crate::events::Ev;
use crate::state::Status;
use crate::tools_core::tests::{POLLS, POLL_EVERY};
use axum::Router;
use chrono::Utc;
use serde_json::json;

fn queued(s: &crate::admin_app::tests::Server) -> usize {
    s.k.read(|st| st.inbox.items().values().filter(|i| i.person == "mo" && i.kind == "observation").count())
}

/// A review of mo's state, stopped where the model would act.
async fn review_run(s: &crate::admin_app::tests::Server) -> String {
    let (_, run) = s.k.start(crate::start::Start::new("mo", "Review the person's state (cadence).", crate::start::Origin::Background)).await.unwrap();
    for _ in 0..POLLS {
        if s.k.read(|st| st.runs[&run].status != Status::Running) {
            break;
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
    s.k.emit("review", Ev::Resumed { run: run.clone() }).await.unwrap();
    run
}

/// The model's `observe` or `interrupt` on `run`, as the run loop records
/// it: what it was told back.
async fn act(s: &crate::admin_app::tests::Server, run: &str, n: usize, tool: &str, input: serde_json::Value) -> (String, bool) {
    let r = s.k.read(|st| st.runs[run].clone());
    let call = format!("c{n}");
    s.k.record_call(&r, &call, "s1", tool, &input).await.unwrap();
    s.k.read(|st| st.runs[run].results.get(&call).map(|r| (r.text.clone(), r.is_error))).unwrap()
}

/// Change 6: `observe` and `interrupt` never silently discard updated news via
/// substring/ID repeat suppression; prior notifications remain attributable data via `told()`.
#[tokio::test(flavor = "multi_thread")]
async fn observe_does_not_suppress_changed_news_and_keeps_prior_receipts() {
    let s = server_with("", |_| Router::new()).await;
    let run = review_run(&s).await;
    let first = json!({
        "what": "Daily schedule paused after three failures.",
        "why": "No next run scheduled.",
        "evidence": "sched_8a2d625bfcc18998e2e2769db2b05dc1"
    });
    let (text, is_error) = act(&s, &run, 0, "observe", first).await;
    assert!(!is_error && text.starts_with("Queued"), "{text}");

    let updated = json!({
        "what": "Daily schedule resumed and failed on a different step.",
        "why": "New failure cause on the same schedule.",
        "evidence": "sched_8a2d625bfcc18998e2e2769db2b05dc1"
    });
    let (text, is_error) = act(&s, &run, 1, "observe", updated).await;
    assert!(!is_error && text.starts_with("Queued"), "changed news sharing an ID must not be suppressed: {text}");
    assert_eq!(queued(&s), 2);
    let told_count = s.k.read(|st| super::told(st, "mo", Utc::now()).len());
    assert_eq!(told_count, 2, "prior receipts remain attributable data");
    s.done().await;
}

/// What the reviews queued before they saw what they had told: each
/// older telling of the same news is dismissed at boot, the newest kept,
/// and news told once stays.
#[tokio::test(flavor = "multi_thread")]
async fn older_tellings_of_the_same_news_are_dismissed() {
    let s = server_with("", |_| Router::new()).await;
    let told = |id: &str, summary: &str| Ev::Item {
        id: id.into(),
        item_kind: "observation".into(),
        task: None,
        run: None,
        person: "mo".into(),
        summary: summary.into(),
        details: json!({ "evidence": "the schedules list" }),
    };
    for (id, summary) in [
        ("item_old", "Two schedules are paused after three consecutive failures each."),
        ("item_once", "A Robinhood deposit was reversed."),
        ("item_new", "Two schedules are paused after three consecutive failures each."),
    ] {
        s.k.emit("kernel", told(id, summary)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(s.k.dismiss_repeated_news().await.unwrap(), 1);
    let open = |id: &str| s.k.read(|st| st.inbox.items()[id].resolution.is_none());
    assert!(!open("item_old") && open("item_new") && open("item_once"));
    assert_eq!(s.k.dismiss_repeated_news().await.unwrap(), 0, "once dismissed, nothing more at the next boot");
    s.done().await;
}

/// Production, 2026-11-27: the person's task list carried every review
/// run, two thousand rows and 2.4 MB the app threw away, downloaded again
/// on each refresh, so a reply showed half a minute late. The list holds
/// what the person asked for; a review is not one.
#[tokio::test(flavor = "multi_thread")]
async fn the_task_list_leaves_out_reviews() {
    let s = server_with("", |_| Router::new()).await;
    let review = review_run(&s).await;
    let (task, _) = s.k.start(crate::start::Start::new("mo", "Write a note.", crate::start::Origin::Request { by: "mo".into() })).await.unwrap();
    let token = s.token("mo").await;
    let (status, v) = s.get(&token, "/v1/tasks").await;
    assert_eq!(status, 200, "{v}");
    let ids: Vec<&str> = v["tasks"].as_array().unwrap().iter().filter_map(|t| t["task_id"].as_str()).collect();
    let review_task = s.k.read(|st| st.runs[&review].task.clone());
    assert!(ids.contains(&task.as_str()), "the person's own task is listed: {ids:?}");
    assert!(!ids.contains(&review_task.as_str()), "a review is not listed: {ids:?}");
    s.done().await;
}

/// The same day: the inbox list carried every observation the person had
/// dismissed, hundreds of them. Dismissed news stays out of it; an answered
/// question stays in, for the approvals history.
#[tokio::test(flavor = "multi_thread")]
async fn the_inbox_list_leaves_out_dismissed_news() {
    let s = server_with("", |_| Router::new()).await;
    let item = |id: &str, kind: &str| Ev::Item {
        id: id.into(),
        item_kind: kind.into(),
        task: None,
        run: None,
        person: "mo".into(),
        summary: "Two schedules are paused.".into(),
        details: json!({}),
    };
    for (id, kind) in [("item_seen", "observation"), ("item_open", "observation"), ("item_asked", "question")] {
        s.k.emit("kernel", item(id, kind)).await.unwrap();
    }
    for (id, decision) in [("item_seen", "dismiss"), ("item_asked", "answer")] {
        s.k.emit("person:mo", Ev::ItemResolved { id: id.into(), decision: decision.into(), scope: None, text: Some("yes".into()) }).await.unwrap();
    }
    let token = s.token("mo").await;
    let (status, v) = s.get(&token, "/v1/inbox").await;
    assert_eq!(status, 200, "{v}");
    let ids: Vec<&str> = v["items"].as_array().unwrap().iter().filter_map(|i| i["id"].as_str()).collect();
    assert!(ids.contains(&"item_open") && ids.contains(&"item_asked"), "{ids:?}");
    assert!(!ids.contains(&"item_seen"), "dismissed news is not listed: {ids:?}");
    s.done().await;
}
