use crate::config::ProactiveCapacity;
use crate::events::Ev;
use crate::state::State;
use crate::wake_budget::{refused_for_class, WakeClass};
use chrono::{Duration, Utc};

/// Eleven ambient wakes in an hour are capped at `ambient_hour_max` (5), while
/// owed wakes can use the full 10/hour rolling aggregate; restarts preserve the count.
#[tokio::test(flavor = "multi_thread")]
async fn eleven_wakes_in_an_hour_start_ten_reviews_and_a_restart_keeps_the_count() {
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let db = crate::log::connect(&s.k.cfg.database.url).await.unwrap();
    db.batch_execute(&crate::log::content_walls_sql("postgres")).await.unwrap();
    let k = &s.k;
    let mut started = 0;
    for i in 0..11 {
        if k.review_wake("mo", format!("task t{i} done"), None).await {
            started += 1;
        }
        let going: Vec<String> = k.read(|s| s.inbox.review_runs().iter().filter(|(_, p)| p.as_str() == "mo").map(|(r, _)| r.clone()).collect());
        for run in going {
            k.emit("kernel", Ev::Cancelled { run, source: None, turn: None }).await.unwrap();
        }
    }
    assert_eq!(started, 10, "eleven owed wakes in an hour started {started} reviews");
    assert_eq!(k.read(|s| s.tasks.values().filter(|t| t.review && t.person == "mo").count()), 10);

    let log = crate::log::Log::read_only(&k.cfg.database.url).await.unwrap();
    let mut replayed = State::default();
    for e in log.load().await.unwrap() {
        replayed.apply(&e);
    }
    let now = Utc::now();
    assert!(crate::wake_budget::refused(&replayed, "mo", now).is_some(), "a restart forgot the wakes");
    assert!(crate::wake_budget::refused(&replayed, "ana", now).is_none(), "one person's wakes counted against another");
    let later = now + Duration::seconds(crate::wake_budget::HOUR_SECS) + Duration::seconds(1);
    assert!(crate::wake_budget::refused(&replayed, "mo", later).is_none(), "the hour passed and the budget did not come back");
    s.done().await;
}

/// The day's budget holds across hours: fifty wakes spread over a day
/// refuse the next one though no hour is full.
#[test]
fn a_day_of_wakes_refuses_the_next_though_no_hour_is_full() {
    let mut s = State::default();
    let start = Utc::now() - Duration::hours(20);
    for i in 0..crate::wake_budget::MAX_WAKES_PER_DAY {
        let at = start + Duration::minutes(20 * i as i64);
        let ev = Ev::ReviewWoken { run: format!("r{i}"), task: format!("t{i}"), person: "mo".into(), reason: "cadence".into() };
        s.apply(&crate::log::Event { seq: i as i64 + 1, at, actor: "kernel".into(), ev });
    }
    let now = start + Duration::minutes(20 * crate::wake_budget::MAX_WAKES_PER_DAY as i64);
    assert!(crate::wake_budget::refused(&s, "mo", now).is_some_and(|why| why.contains("day")), "the day's fifty did not refuse the next");
}

/// Protected owed reserve floor (Revision 2 §3.1):
/// - After 24 ambient + 6 initiative starts, 20 owed starts remain available.
/// - After 35 owed starts, owed work still gets the remaining 15 starts (floor, never ceiling),
///   while ambient/initiative cannot consume capacity reserved for owed work.
#[test]
fn owed_reserve_is_a_protected_floor_never_a_ceiling() {
    let cap = ProactiveCapacity::default();
    assert!(cap.validate().is_ok());

    // Case 1: 24 ambient + 6 initiative spread over the day -> both ambient and initiative capped, 20 owed available!
    let mut s = State::default();
    let start = Utc::now() - Duration::hours(18);
    let mut seq = 1i64;
    for i in 0..24 {
        let at = start + Duration::minutes(30 * i);
        let ev = Ev::ReviewWoken { run: format!("ra{i}"), task: format!("ta{i}"), person: "mo".into(), reason: "1 new in gmail".into() };
        s.apply(&crate::log::Event { seq, at, actor: "kernel".into(), ev });
        seq += 1;
    }
    for i in 0..6 {
        let at = start + Duration::minutes(120 * i + 10);
        let ev = Ev::ReviewWoken { run: format!("ri{i}"), task: format!("ti{i}"), person: "mo".into(), reason: "cadence".into() };
        s.apply(&crate::log::Event { seq, at, actor: "kernel".into(), ev });
        seq += 1;
    }
    let now = Utc::now();
    assert!(refused_for_class(&s, "mo", WakeClass::Ambient, &cap, now).is_some(), "ambient must stop at 24/day");
    assert!(refused_for_class(&s, "mo", WakeClass::Initiative, &cap, now).is_some(), "initiative must stop at 6/day");
    assert!(refused_for_class(&s, "mo", WakeClass::Owed, &cap, now).is_none(), "20 owed starts must remain available");

    // Case 2: 35 owed starts spread over the day -> owed still allowed up to 50 total!
    let mut s2 = State::default();
    for i in 0..35 {
        let at = start + Duration::minutes(25 * i);
        let ev = Ev::ReviewWoken { run: format!("ro{i}"), task: format!("to{i}"), person: "mo".into(), reason: format!("open w{i} replied") };
        s2.apply(&crate::log::Event { seq: i + 1, at, actor: "kernel".into(), ev });
    }
    assert!(refused_for_class(&s2, "mo", WakeClass::Owed, &cap, now).is_none(), "owed reserve is a floor, never a ceiling");

    // Case 3: Validation preserves configured zeroes and rejects inconsistent reserves.
    let mut zeros = cap.clone();
    zeros.ambient_hour_max = 0;
    zeros.ambient_day_max = 0;
    zeros.initiative_hour_max = 0;
    zeros.initiative_day_max = 0;
    assert!(zeros.validate().is_ok());

    let mut bad = cap;
    bad.owed_day_reserve = 51;
    assert!(bad.validate().is_err());
}

/// New mail arriving one message at a time wakes one review, not one each:
/// after a review of new items, more gather until the window has passed.
#[tokio::test(flavor = "multi_thread")]
async fn new_items_gather_into_one_review_unless_bypassed() {
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let db = crate::log::connect(&s.k.cfg.database.url).await.unwrap();
    db.batch_execute(&crate::log::content_walls_sql("postgres")).await.unwrap();
    let k = &s.k;
    let end_reviews = || async {
        let going: Vec<String> = k.read(|s| s.inbox.review_runs().iter().filter(|(_, p)| p.as_str() == "mo").map(|(r, _)| r.clone()).collect());
        for run in going {
            k.emit("kernel", Ev::Cancelled { run, source: None, turn: None }).await.unwrap();
        }
    };
    let mut started = vec![];
    for _ in 0..3 {
        started.push(k.review_wake_items("mo", "mail", 1, false).await);
        end_reviews().await;
    }
    assert_eq!(started, [true, false, false], "each new email woke its own review");
    assert!(k.review_wake_items("mo", "github", 1, true).await, "explicit bypass waited for the window");
    end_reviews().await;
    let gather = crate::wake_budget::ARRIVAL_GATHER_MINUTES;
    let after = Utc::now() + Duration::minutes(i64::from(gather)) + Duration::seconds(1);
    assert!(k.read(|s| crate::wake_budget::gathering(s, "mo", Utc::now(), gather)), "the window closed at once");
    assert!(!k.read(|s| crate::wake_budget::gathering(s, "mo", after, gather)), "the window never closed: the gathered items would never be read");
    assert!(!k.read(|s| crate::wake_budget::gathering(s, "mo", Utc::now(), 0)), "0 must disable gathering");
    assert!(!k.read(|s| crate::wake_budget::gathering(s, "ana", Utc::now(), gather)), "one person's review held another's mail");
    s.done().await;
}

/// Optional daily token and USD ceilings on `ProactiveCapacity` are enforced
/// per class and in aggregate, and active foreground or pending owed work
/// defers non-owed (`Ambient` / `Initiative`) background starts.
#[test]
fn proactive_capacity_enforces_token_usd_caps_and_foreground_protection() {
    use serde_json::json;
    let mut s = State::default();
    let now = Utc::now();
    let cfg = json!({
        "adapter": "anthropic",
        "model": "m",
        "max_retries": 0,
        "max_tokens": 1024,
        "budget": { "max_usd": 5.0, "max_actions": 10, "max_model_calls": 10 },
        "verifier": false,
        "instructions": "test",
        "harness": "test"
    });
    let ev_vals = vec![
        json!({ "kind": "task_created", "task": "ta1", "run": "ra1", "person": "mo", "text": "ambient", "config": cfg }),
        json!({ "kind": "review_woken", "run": "ra1", "task": "ta1", "person": "mo", "reason": "1 new in gmail" }),
        json!({
            "kind": "model_reply",
            "run": "ra1",
            "step": 0,
            "blocks": [],
            "served_model": "m",
            "stop": "end_turn",
            "usage": { "input_tokens": 500, "output_tokens": 200, "cache_read_tokens": 0, "cache_write_tokens": 0, "cost_usd": 0.25 }
        }),
        json!({ "kind": "completed", "run": "ra1", "summary": "ok" }),
    ];
    for (i, v) in ev_vals.into_iter().enumerate() {
        let ev: Ev = serde_json::from_value(v).unwrap();
        s.apply(&crate::log::Event { seq: i as i64 + 1, at: now - Duration::minutes(5), actor: "kernel".into(), ev });
    }

    let mut cap = ProactiveCapacity { ambient_day_max_input_tokens: Some(500), ..ProactiveCapacity::default() };
    assert!(refused_for_class(&s, "mo", WakeClass::Ambient, &cap, now).is_some(), "ambient input token cap must refuse");
    assert!(refused_for_class(&s, "mo", WakeClass::Owed, &cap, now).is_none(), "owed class must not be blocked by ambient token cap");

    cap.ambient_day_max_input_tokens = None;
    cap.ambient_day_max_output_tokens = Some(200);
    assert!(refused_for_class(&s, "mo", WakeClass::Ambient, &cap, now).is_some(), "ambient output token cap must refuse");

    cap.ambient_day_max_output_tokens = None;
    cap.total_day_max_usd = Some(0.25);
    assert!(refused_for_class(&s, "mo", WakeClass::Owed, &cap, now).is_some(), "total background USD cap must refuse all classes");

    // Foreground active run defers Ambient and Initiative without blocking Owed.
    cap.total_day_max_usd = None;
    let fg_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "fg1", "run": "rfg1", "person": "mo", "text": "chat", "config": cfg
    }))
    .unwrap();
    s.apply(&crate::log::Event { seq: 10, at: now - Duration::seconds(5), actor: "person:mo".into(), ev: fg_ev });
    assert!(refused_for_class(&s, "mo", WakeClass::Ambient, &cap, now).is_some(), "foreground run must defer ambient");
    assert!(refused_for_class(&s, "mo", WakeClass::Initiative, &cap, now).is_some(), "foreground run must defer initiative");
    assert!(refused_for_class(&s, "mo", WakeClass::Owed, &cap, now).is_none(), "owed work remains eligible");

    // In-flight spend_holds count toward daily USD caps before usage events commit.
    let mut cap_usd = ProactiveCapacity { total_day_max_usd: Some(0.50), ..ProactiveCapacity::default() };
    let hold = crate::spend::holds::Hold { runs: vec!["ra1".into()], grant: None, person: Some("mo".into()), usd: 0.30, actions: 0, actions_at: 0 };
    assert!(crate::wake_budget::refused_for_class_with_holds(&s, "mo", WakeClass::Owed, &cap_usd, now, &[]).is_none());
    assert!(
        crate::wake_budget::refused_for_class_with_holds(&s, "mo", WakeClass::Owed, &cap_usd, now, std::slice::from_ref(&hold)).is_some(),
        "in-flight spend hold must enforce total_day_max_usd"
    );
    cap_usd.total_day_max_usd = None;
    cap_usd.ambient_day_max_usd = Some(0.50);
    assert!(
        crate::wake_budget::refused_for_class_with_holds(&s, "mo", WakeClass::Ambient, &cap_usd, now, &[hold]).is_some(),
        "in-flight spend hold on ambient run must enforce ambient_day_max_usd"
    );
}
