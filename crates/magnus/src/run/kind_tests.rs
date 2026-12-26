//! Every kind of run against every question asked of it, from a log; and
//! the two places authority was read off the run's own task instead of
//! through its parents (2026-11-13-run-kind).

use super::{OutcomeReturn, Prompt, RunKind};
use crate::events::Ev;
use crate::log::Event;
use crate::state::State;
use serde_json::{json, Value};

fn apply(s: &mut State, actor: &str, ev: Ev) {
    let seq = s.last_seq + 1;
    s.apply(&Event { seq, at: chrono::Utc::now(), actor: actor.into(), ev });
}

fn ev(s: &mut State, actor: &str, e: Value) {
    apply(s, actor, serde_json::from_value(e).unwrap());
}

/// A task and its run `r_{task}`; a returning one carries `returns_outcome`.
fn task(s: &mut State, actor: &str, task: &str, chat: Value, returns: bool) {
    let modules = if returns { json!({ crate::outcomes::MODULE: true }) } else { json!({}) };
    let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 7, "max_actions": 9, "max_usd": 3.0 }, "verifier": false, "instructions": "", "harness": "", "modules": modules });
    ev(s, actor, json!({ "kind": "task_created", "task": task, "run": format!("r_{task}"), "person": "carol", "text": "x", "config": config, "chat": chat }));
}

/// A sub-agent `r_{task}` of `parent`, recorded before its task as
/// `start_sub_agent` records it.
fn sub(s: &mut State, parent: &str, task: &str) {
    ev(s, "kernel", json!({ "kind": "sub_agent", "child": format!("r_{task}"), "parent": parent, "tools": [] }));
    self::task(s, &format!("run:{parent}"), task, Value::Null, false);
}

/// One of every kind, and a sub-agent of each top kind that differs.
fn every_kind() -> State {
    let mut s = State::default();
    task(&mut s, "person:carol", "turn", json!({ "thread": "th", "turn": true }), false);
    task(&mut s, "chat:r_turn", "fromchat", json!({ "thread": "th", "turn": false, "from_run": "r_turn" }), true);
    task(&mut s, "outcome:fromchat", "oturn", json!({ "thread": "th", "turn": true }), false);
    // A turn started for open work, in the same write as its turn_started.
    ev(&mut s, "kernel", json!({ "kind": "open_work", "change": "set", "id": "work_1", "person": "carol", "run": "r_turn", "thread": "th", "status": "waiting" }));
    task(&mut s, "open_work:work_1:0", "wturn", json!({ "thread": "th", "turn": true }), false);
    ev(&mut s, "kernel", json!({ "kind": "open_work", "change": "turn_started", "id": "work_1", "person": "carol", "run": "r_wturn", "why": "replied" }));
    task(&mut s, "person:carol", "plain", Value::Null, false);
    task(&mut s, "schedule:sc1", "sched", json!({ "thread": "schedule-sc1", "turn": false }), true);
    task(&mut s, "review", "review", Value::Null, false);
    task(&mut s, "poll", "poll", Value::Null, false);
    sub(&mut s, "r_turn", "sub_turn");
    sub(&mut s, "r_review", "sub_review");
    sub(&mut s, "r_sched", "sub_sched");
    // A sub-agent's own sub-agent has the kind of the run at the top.
    sub(&mut s, "r_sub_sched", "sub_sub_sched");
    s
}

/// The answers to every question, in the order of the table below.
#[derive(Debug, PartialEq)]
struct Answers {
    chat: bool,
    background: bool,
    scheduled: bool,
    unattended: bool,
    loop_governed: bool,
    wakes_review: bool,
    label: &'static str,
    outcome: Option<OutcomeReturn>,
}

fn answers(s: &State, run: &str) -> Answers {
    let k = s.run_kind(run);
    Answers {
        chat: k.is_chat_turn(),
        background: k.is_background(),
        scheduled: k.under_schedule(),
        unattended: k.unattended(),
        loop_governed: k.loop_governed(),
        wakes_review: s.end_wakes_review(run),
        label: k.label(),
        outcome: s.outcome_return(run),
    }
}

#[test]
fn every_kind_answers_every_question() {
    use OutcomeReturn::*;
    let s = every_kind();
    let sub_of = |k: RunKind| RunKind::SubAgent(Box::new(k));
    #[rustfmt::skip]
    let table: Vec<(&str, RunKind, Answers)> = vec![
        // run, kind, then (chat turn, background,
        // under schedule, unattended, loop governed, end wakes review,
        // label, outcome)
        ("r_turn", RunKind::ChatTurn, a(true, false, false, false, false, false, "chat", None)),
        ("r_oturn", RunKind::OutcomeTurn, a(true, false, false, false, false, false, "chat", None)),
        // A work turn talks in its conversation, but is Magnus's own: governed, and unwatched.
        ("r_wturn", RunKind::WorkTurn, a(true, false, false, true, true, false, "chat", None)),
        ("r_plain", RunKind::Task, a(false, false, false, false, false, true, "task", None)),
        ("r_fromchat", RunKind::Task, a(false, false, false, false, false, false, "task", Some(ToConversation))),
        ("r_sched", RunKind::Scheduled, a(false, false, true, true, true, false, "scheduled", Some(ToScheduleThread))),
        ("r_review", RunKind::Review, a(false, true, false, true, true, false, "background", None)),
        ("r_poll", RunKind::Poll, a(false, true, false, true, false, false, "background", None)),
        ("r_sub_turn", sub_of(RunKind::ChatTurn), a(false, false, false, false, false, false, "sub_agent", Some(ToParent))),
        ("r_sub_review", sub_of(RunKind::Review), a(false, true, false, true, true, false, "sub_agent", Some(ToParent))),
        ("r_sub_sched", sub_of(RunKind::Scheduled), a(false, false, true, true, true, false, "sub_agent", Some(ToParent))),
        // A run the log does not hold answers as a plain task.
        ("r_gone", RunKind::Task, a(false, false, false, false, false, true, "task", None)),
    ];
    for (run, kind, want) in table {
        assert_eq!(s.run_kind(run), kind, "{run} is the wrong kind");
        assert_eq!(answers(&s, run), want, "{run} answers wrongly");
    }
    // Only a scheduled run's failure keeps its own notice in the inbox.
    assert!([ToParent, ToConversation].iter().all(|o| o.replaces_notice()) && !ToScheduleThread.replaces_notice());
}

#[allow(clippy::too_many_arguments)]
fn a(chat: bool, background: bool, scheduled: bool, unattended: bool, loop_governed: bool, wakes_review: bool, label: &'static str, outcome: Option<OutcomeReturn>) -> Answers {
    Answers { chat, background, scheduled, unattended, loop_governed, wakes_review, label, outcome }
}

/// A sub-agent of a review left waiting on a question is ended with it, as
/// the review would be, and its card is put away; one waiting on an ask
/// waits on. It was read off its own task, so it was left waiting forever.
#[test]
fn a_sub_agent_of_a_review_left_on_a_question_is_settled() {
    let mut s = every_kind();
    sub(&mut s, "r_review", "sub_asks");
    for (task, item_kind, reason) in [("sub_review", "question", "question"), ("sub_asks", "approval", "approval"), ("plain", "question", "question")] {
        let (run, item) = (format!("r_{task}"), format!("i_{task}"));
        ev(&mut s, "kernel", json!({ "kind": "item", "id": item, "item_kind": item_kind, "task": task, "run": run, "person": "carol", "summary": "?" }));
        ev(&mut s, "kernel", json!({ "kind": "suspended", "run": run, "reason": reason, "item": item }));
    }
    let (runs, items) = s.background_to_settle();
    assert_eq!(runs, vec!["r_sub_review".to_string()], "a sub-agent of a review was left waiting on its person");
    assert_eq!(items, vec!["i_sub_review".to_string()], "a sub-agent of a review left its card up");
}

/// A sub-agent of a review or of a scheduled run is held to the loop
/// policy as its top run is: where the org forbids `interrupt`, it may not
/// interrupt either (owner, 2026-11-13). It was read off its own task,
/// which is neither, so it interrupted where its top run could not.
#[test]
fn a_sub_agent_is_held_to_its_top_runs_loop_policy() {
    let mut s = every_kind();
    ev(&mut s, "person:alice", json!({ "kind": "policy_set", "layer": "org", "cedar": "forbid(principal, action == Action::\"interrupt\", resource);" }));
    let carol: crate::config::Person = serde_json::from_value(json!({ "id": "carol" })).unwrap();
    let deny = |run: &str, op: &str| s.loop_deny(&s.runs[run], Some(&carol), op, None);
    for run in ["r_review", "r_sched", "r_sub_review", "r_sub_sched", "r_sub_sub_sched"] {
        assert!(deny(run, "interrupt").is_some(), "{run} interrupted where the org forbids it");
        assert!(deny(run, "suggest").is_none(), "{run} was denied a suggestion the org allows");
    }
    for run in ["r_plain", "r_turn", "r_sub_turn", "r_poll"] {
        assert!(deny(run, "interrupt").is_none(), "{run} is person-directed work, which the loop policy does not govern");
    }
    // A governed run with no person, or a sub-agent whose top run's task is
    // gone, is denied, never let through.
    assert!(s.loop_deny(&s.runs["r_sub_review"], None, "suggest", None).is_some(), "a sub-agent of a review with no person was let through");
    s.tasks.remove("review");
    assert!(s.loop_deny(&s.runs["r_sub_review"], Some(&carol), "suggest", None).is_some(), "a sub-agent whose top run has no task was let through");
}

#[test]
fn a_system_task_that_finished_well_wakes_no_review() {
    let mut s = State::default();
    let config = |modules: Value| json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 7, "max_actions": 9, "max_usd": 3.0 }, "verifier": false, "instructions": "", "harness": "", "modules": modules });
    for (t, modules) in [("beat", json!({ crate::outcomes::SYSTEM_MODULE: true })), ("beat2", json!({ crate::outcomes::SYSTEM_MODULE: true })), ("other", json!({}))] {
        ev(&mut s, "schedule:sc1", json!({ "kind": "task_created", "task": t, "run": format!("r_{t}"), "person": "carol", "text": "x", "config": config(modules) }));
    }
    ev(&mut s, "kernel", json!({ "kind": "completed", "run": "r_beat", "summary": "nothing needs you" }));
    ev(&mut s, "kernel", json!({ "kind": "failed", "run": "r_beat2", "reason": "the mail app was down", "by": "kernel" }));
    ev(&mut s, "kernel", json!({ "kind": "completed", "run": "r_other", "summary": "done" }));
    assert!(!s.end_wakes_review("r_beat"), "a heartbeat that found nothing ends quietly");
    assert!(s.end_wakes_review("r_beat2"), "a failed one still wakes a review");
    assert!(s.end_wakes_review("r_other"), "another schedule's run still wakes one");
}
