//! Phase 3 unit tests: concurrent multi-branch objectives, lineage spend caps,
//! atomic branch completion wakes, and cross-channel open_work continuity.

use super::*;
use crate::events::Ev;
use crate::open_work::{Change, CommandApplied, Status, WorkOp};
use crate::tools::Label;
use chrono::Utc;
use serde_json::json;

fn apply_op(s: &mut crate::state::State, seq: i64, id: &str, person: &str, rev: u64, op: WorkOp) {
    apply_op_with_text(s, seq, id, person, rev, op, "Launch campaign", "");
}

#[allow(clippy::too_many_arguments)]
fn apply_op_with_text(s: &mut crate::state::State, seq: i64, id: &str, person: &str, rev: u64, op: WorkOp, what: &str, reason: &str) {
    let ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
        v: 1,
        id: id.into(),
        person: person.into(),
        run: Some("r_main".into()),
        command_id: format!("cmd_{seq}"),
        command_digest: format!("d_{seq}"),
        expected_revision: rev.saturating_sub(1),
        resulting_revision: rev,
        operation: op,
        what: what.into(),
        waiting_from: String::new(),
        note: String::new(),
        reason: reason.into(),
        blocker_summary: String::new(),
    })));
    s.apply(&crate::log::Event { seq, at: Utc::now(), actor: "kernel".into(), ev });
}

#[test]
fn multi_branch_status_stays_active_when_one_branch_blocks_and_transitions_on_completion() {
    let mut s = crate::state::State::default();
    apply_op(
        &mut s,
        1,
        "ow_1",
        "alice",
        1,
        WorkOp::Create { goal_ref: Some("t1".into()), task: Some("t1".into()), thread: None, label: Label::PRINCIPAL, max_lineage_usd: Some(5.0), channel_origin: None },
    );
    apply_op_with_text(
        &mut s,
        2,
        "ow_1",
        "alice",
        2,
        WorkOp::SpawnBranch { branch_id: "b1".into(), task_id: Some("t_b1".into()), run_id: Some("r_b1".into()), budget_usd: Some(2.0) },
        "Draft deck",
        "",
    );
    apply_op_with_text(
        &mut s,
        3,
        "ow_1",
        "alice",
        3,
        WorkOp::SpawnBranch { branch_id: "b2".into(), task_id: Some("t_b2".into()), run_id: Some("r_b2".into()), budget_usd: Some(2.0) },
        "Email vendor",
        "",
    );
    let initial = s.open_work.get("ow_1").unwrap();
    assert_eq!(initial.status, Status::Active);
    assert_eq!(initial.max_lineage_usd, Some(5.0));
    assert_eq!(initial.branches[0].label, "Draft deck");

    // Blocking b2 leaves the objective Active because b1 is still Active!
    apply_op(&mut s, 4, "ow_1", "alice", 4, WorkOp::SetBranchBlocker { branch_id: "b2".into(), request_id: Some("req_1".into()) });
    assert_eq!(s.open_work.get("ow_1").unwrap().status, Status::Active, "a single blocked branch must not stall an active sibling branch");

    // Once b1 completes, only blocked b2 remains -> objective becomes NeedsYou!
    apply_op(&mut s, 5, "ow_1", "alice", 5, WorkOp::CompleteBranch { branch_id: "b1".into(), evidence_refs: vec!["art_deck".into()] });
    let item = s.open_work.get("ow_1").unwrap();
    assert_eq!(item.status, Status::NeedsYou);
    assert!(item.evidence_refs.contains(&"art_deck".to_string()));

    // Clearing b2's blocker via clear_work_blocker_event returns the objective to Active.
    let (_, clear_ev) = Kernel::clear_work_blocker_event(&s, "alice", "ow_1", "req_1").expect("branch blocker must clear");
    s.apply(&crate::log::Event { seq: 6, at: Utc::now(), actor: "kernel".into(), ev: clear_ev });
    assert_eq!(s.open_work.get("ow_1").unwrap().status, Status::Active);
}

#[test]
fn branch_budget_cap_stops_run_and_completion_emits_atomic_parent_wake() {
    let mut s = crate::state::State::default();
    let cfg = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 10, "max_actions": 10, "max_usd": 10.0 }, "verifier": false, "instructions": "", "harness": "" });
    let ev = serde_json::from_value(json!({ "kind": "task_created", "task": "t_b1", "run": "r_b1", "person": "alice", "text": "branch work", "config": cfg })).unwrap();
    s.apply(&crate::log::Event { seq: 1, at: Utc::now(), actor: "person:alice".into(), ev });
    apply_op(
        &mut s,
        2,
        "ow_1",
        "alice",
        1,
        WorkOp::Create { goal_ref: Some("t_main".into()), task: Some("t_main".into()), thread: None, label: Label::PRINCIPAL, max_lineage_usd: Some(1.0), channel_origin: None },
    );
    apply_op_with_text(
        &mut s,
        3,
        "ow_1",
        "alice",
        2,
        WorkOp::SpawnBranch { branch_id: "b1".into(), task_id: Some("t_b1".into()), run_id: Some("r_b1".into()), budget_usd: Some(0.50) },
        "Research",
        "",
    );

    // Under cap -> allowed.
    s.runs.get_mut("r_b1").unwrap().usd = 0.25;
    assert!(objective_lineage_budget_stop(&s, s.runs.get("r_b1").unwrap()).is_none());

    // At/over branch cap -> stopped.
    s.runs.get_mut("r_b1").unwrap().usd = 0.55;
    let stop = objective_lineage_budget_stop(&s, s.runs.get("r_b1").unwrap()).expect("branch budget cap must stop overspending branch");
    assert_eq!(stop.reason, "budget");

    // Atomic branch completion produces CompleteBranch + DeliveryBatchCreated wake.
    let evs = branch_completion_events(&s, "r_b1", true, &["ev_1".into()]);
    assert_eq!(evs.len(), 2);
    assert!(matches!(evs[0].1, Ev::OpenWork(Change::CommandApplied(_))));
    assert!(matches!(evs[1].1, Ev::Attention(crate::attention::Change::DeliveryBatch { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_channel_binding_attaches_channel_origin_and_wakes_open_work() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    srv.k
        .emit(
            "kernel",
            Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                v: 1,
                id: "ow_ch".into(),
                person: "mo".into(),
                run: Some("r_ch".into()),
                command_id: "cmd_create_ch".into(),
                command_digest: "d_ch".into(),
                expected_revision: 0,
                resulting_revision: 1,
                operation: WorkOp::Create {
                    goal_ref: Some("t_ch".into()),
                    task: Some("t_ch".into()),
                    thread: Some("thr_slack_1".into()),
                    label: Label::PRINCIPAL,
                    max_lineage_usd: None,
                    channel_origin: None,
                },
                what: "Monitor vendor quote".into(),
                waiting_from: String::new(),
                note: String::new(),
                reason: String::new(),
                blocker_summary: String::new(),
            }))),
        )
        .await
        .unwrap();

    srv.k.bind_channel_to_thread_work("mo", "slack", "thr_slack_1", "task_reply_1").await.unwrap();
    let item = srv.k.read(|s| s.open_work.get("ow_ch").cloned()).unwrap();
    assert_eq!(item.channel_origin.as_ref().map(|c| c.channel.as_str()), Some("slack"));
    assert_eq!(item.channel_origin.as_ref().and_then(|c| c.thread.as_deref()), Some("thr_slack_1"));
    srv.done().await;
}
