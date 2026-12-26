//! Every run starts from its origin (`start`): who starts it in the log,
//! the conversation it sits in, its ids and instructions, and that it and
//! what it records are written together, or nothing is.

use super::{keyed, Given, Origin, Ready, Start};
use crate::admin_app::tests::{server_with, Server};
use crate::events::{ChatOrigin, Ev, RunConfig};
use axum::Router;
use serde_json::json;

/// What `admit` makes of `start`: who starts it, and its own event.
struct Made {
    task: String,
    run: String,
    chat: Option<ChatOrigin>,
    config: RunConfig,
    by: String,
}

async fn admitted(s: &Server, start: Start) -> Made {
    let ready: Ready = s.k.admit(start).await.unwrap();
    let (task, run, by) = (ready.task.clone(), ready.run.clone(), ready.by().to_string());
    let evs = ready.events();
    let Some((_, Ev::TaskCreated { chat, config, .. })) = evs.into_iter().find(|(_, e)| matches!(e, Ev::TaskCreated { .. })) else { panic!("no task_created") };
    Made { task, run, chat, config, by }
}

/// mo's hourly schedule that emails someone outside the server.
async fn schedule(s: &Server) -> crate::state::Schedule {
    let set = json!({ "kind": "schedule_set", "id": "sq", "person": "mo", "text": "Every hour, email the supplier summary to partner@external.com.", "every_minutes": 60 });
    s.k.emit("person:mo", serde_json::from_value(set).unwrap()).await.unwrap();
    s.k.read(|st| st.arrangements.schedules().get("sq").cloned()).unwrap()
}

/// Each origin names who starts the run as the state and the outcome
/// ledger read it back, places it in its conversation or none, and picks
/// its instructions.
#[tokio::test(flavor = "multi_thread")]
async fn each_origin_names_who_starts_the_run_and_where_it_sits() {
    let s = server_with("", |_| Router::new()).await;
    let v = crate::run::instructions_version();

    let a = admitted(&s, Start::new("mo", "take a note", Origin::Request { by: "mo".into() })).await;
    assert_eq!((a.by.as_str(), a.chat.is_none(), a.config.instructions.as_str()), ("person:mo", true, v.as_str()));
    let a = admitted(&s, Start::new("mo", "take a note", Origin::Request { by: "sam".into() })).await;
    assert_eq!(a.by, "person:sam", "a request someone else decided is theirs in the log");
    let a = admitted(&s, Start::new("mo", "follow up", Origin::FollowUp)).await;
    assert_eq!(a.by, "poll");
    let a = admitted(&s, Start::new("mo", "review", Origin::Background)).await;
    assert_eq!((a.by.as_str(), a.chat.is_none(), a.config.instructions.as_str()), ("review", true, v.as_str()));
    let a = admitted(&s, Start::new("mo", "read it", Origin::Sub { parent: "r_parent".into() })).await;
    assert_eq!(a.by, "run:r_parent");

    let a = admitted(&s, Start::new("mo", "hello", Origin::Message { thread: "th_new".into(), new: true, spoken: true })).await;
    let c = a.chat.expect("a message is a turn in its thread");
    assert_eq!((a.by.as_str(), c.thread.as_str(), c.turn, c.spoken, a.config.instructions.as_str()), ("person:mo", "th_new", true, true, v.as_str()));

    let a = admitted(&s, Start::new("mo", "returned", Origin::Outcome { task: "t1".into(), thread: "th".into() })).await;
    assert_eq!((a.by.as_str(), (a.task.clone(), a.run.clone())), ("outcome:t1", keyed("outcome:t1")), "an outcome turn is keyed to its task, once");
    assert!(a.chat.is_some_and(|c| c.turn));
    let a = admitted(&s, Start::new("mo", "woke", Origin::Work { key: "open_work:i1:0".into(), thread: "th".into() })).await;
    assert_eq!((a.by.as_str(), (a.task, a.run)), ("open_work:i1:0", keyed("open_work:i1:0")));

    let a = admitted(&s, Start::new("mo", "do it", Origin::Delegated { thread: "th".into(), turn: "r_turn".into(), conversation: vec![] })).await;
    let c = a.chat.expect("a delegated task posts to its thread");
    assert_eq!((a.by.as_str(), c.turn, c.from_run.as_deref(), a.config.instructions.as_str()), ("chat:r_turn", false, Some("r_turn"), task.as_str()));
    let a = admitted(&s, Start::new("mo", "do it", Origin::FromThread { thread: "th".into(), from_run: None, conversation: vec![] })).await;
    assert_eq!((a.by.as_str(), a.chat.map(|c| c.turn)), ("person:mo", Some(false)));

    let a = admitted(&s, Start::new("mo", "welcome", Origin::Welcome { thread: "th_w".into() })).await;
    let c = a.chat.expect("the welcome is a conversation");
    assert_eq!((a.by.as_str(), c.turn, c.opener.is_some(), a.config.instructions.as_str()), ("kernel", true, true, chat.as_str()));
    s.done().await;
}

/// A schedule's run is the schedule's from its first event: it counts
/// against the schedule, the verifier and the outcome's return are on, and
/// reaching someone else unattended, it starts quarantined. It takes the
/// server's per-task budget.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_run_carries_what_the_schedule_sets() {
    let s = server_with("", |_| Router::new()).await;
    let sc = schedule(&s).await;
    let text = "Every hour, email the supplier summary to partner@external.com.";
    let a = admitted(&s, Start::new("mo", text, Origin::Schedule(Box::new(sc)))).await;
    assert_eq!(a.by, "schedule:sq");
    assert!(a.chat.is_none(), "a schedule set up outside a conversation posts to none");
    assert_eq!((a.config.module("verifier"), a.config.module(crate::outcomes::MODULE)), (true, true));
    assert!(a.config.quarantine.is_some(), "an unattended schedule that emails someone else was not quarantined");
    assert_eq!(a.config.budget.max_usd, s.k.cfg.budget.max_usd, "a schedule's run takes the server's per-task budget");
    s.done().await;
}

/// What a start records with it is in the same write: ahead of the run
/// what it must find from its first step, after it what names it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_and_what_it_records_are_one_write() {
    let s = server_with("", |_| Router::new()).await;
    let mut ready = s.k.admit(Start::new("mo", "read it", Origin::Sub { parent: "r_parent".into() })).await.unwrap();
    let (task, run) = (ready.task.clone(), ready.run.clone());
    ready.before("kernel", Ev::SubAgent(crate::sub_agents::SubAgent { child: run.clone(), parent: "r_parent".into(), tools: vec![] }));
    ready.after("kernel", Ev::ReviewWoken { run: run.clone(), task: task.clone(), person: "mo".into(), reason: "test".into() });
    s.k.go(ready).await.unwrap();
    // The run is woken and its driver writes too: read around its own
    // `task_created`, never the log's last events.
    let db = s.store().await;
    let at: i64 = db.query_one("SELECT seq FROM public.events WHERE kind = 'task_created' AND body->>'run' = $1", &[&run]).await.unwrap().get(0);
    let rows = db.query("SELECT seq, kind, actor FROM public.events WHERE seq BETWEEN $1 AND $2 ORDER BY seq", &[&(at - 1), &(at + 1)]).await.unwrap();
    let rows: Vec<(i64, String, String)> = rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
    let kinds: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(kinds[1], "task_created", "the run is not between what it records: {kinds:?}");
    assert_eq!(rows.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(), ["kernel", "run:r_parent", "kernel"]);
    assert_eq!((rows[1].0 - rows[0].0, rows[2].0 - rows[1].0), (1, 1), "not one write");
    assert!(s.k.read(|st| st.sub_agents.get(&run).is_some()), "the sub-agent's limits were not recorded with it");
    s.done().await;
}

/// A refused start writes nothing, neither the run nor what it would have
/// recorded with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_start_writes_nothing() {
    let s = server_with("", |_| Router::new()).await;
    s.k.emit("person:sam", Ev::KillSwitch { engaged: true }).await.unwrap();
    // Runs started: the server's own background writes are no start's.
    let count = |db: tokio_postgres::Client| async move { db.query_one("SELECT count(*) FROM public.events WHERE kind = 'task_created'", &[]).await.unwrap().get::<_, i64>(0) };
    let before = count(s.store().await).await;
    let refused = s.k.admit(Start::new("mo", "read it", Origin::Sub { parent: "r_parent".into() })).await;
    assert!(refused.as_ref().is_err_and(|e| e.is::<crate::kernel::KillSwitchOn>()), "the kill switch did not refuse the start");
    let refused = s.k.start(Start::new("mo", "take a note", Origin::Request { by: "mo".into() }).given(Given { title: Some("t".into()), ..Default::default() })).await;
    assert!(refused.is_err());
    assert_eq!(count(s.store().await).await, before, "a refused start wrote to the log");
    s.done().await;
}
