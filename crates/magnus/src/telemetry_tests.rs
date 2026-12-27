//! Unit tests for Phase 0 objective ECR & cache-hit telemetry.

use crate::config::Budget;
use crate::events::{ChatOrigin, Ev, ModelReplyPayload, RunConfig};
use crate::log::Event;
use crate::open_work::{Change as WorkChange, CommandApplied, WorkOp};
use crate::state::State;
use crate::telemetry::{aggregate_for_window, cache_hit_ratio_pct, objectives_for_person};
use crate::tools::Label;
use chrono::{Duration, Utc};
use magnus_adapter_proto::Usage;
use serde_json::json;

fn apply(s: &mut State, seq: i64, at: chrono::DateTime<Utc>, ev: Ev) {
    s.apply(&Event { seq, at, actor: "test".into(), ev });
}

fn test_run_config() -> RunConfig {
    RunConfig {
        adapter: "anthropic".into(),
        model: "claude".into(),
        max_retries: 2,
        max_tokens: 4096,
        budget: Budget::default(),
        verifier: false,
        instructions: String::new(),
        harness: String::new(),
        playbook: 0,
        modules: Default::default(),
        escalate_to: None,
        lost: Default::default(),
        verifier_model: None,
        reasoning: None,
        quarantine: None,
    }
}

fn task_created(task: &str, run: &str, person: &str, thread: &str) -> Ev {
    Ev::TaskCreated {
        task: task.into(),
        run: run.into(),
        person: person.into(),
        text: "Work".into(),
        attachments: vec![],
        config: test_run_config(),
        experiment: None,
        chat: Some(ChatOrigin { thread: thread.into(), turn: false, from_run: None, conversation: vec![], opener: None, spoken: false }),
        label: None,
        explicit_label: false,
        title: None,
        files: vec![],
        project: None,
        scope: None,
        grant: None,
    }
}

fn work_cmd(id: &str, person: &str, run: Option<&str>, cmd: &str, expected_revision: u64, resulting_revision: u64, op: WorkOp) -> Ev {
    Ev::OpenWork(WorkChange::CommandApplied(Box::new(CommandApplied {
        v: 1,
        id: id.into(),
        person: person.into(),
        run: run.map(String::from),
        command_id: cmd.into(),
        command_digest: format!("dig-{cmd}"),
        expected_revision,
        resulting_revision,
        operation: op,
        what: "Work".into(),
        waiting_from: String::new(),
        note: String::new(),
        reason: String::new(),
        blocker_summary: String::new(),
    })))
}

#[test]
fn cache_hit_ratio_handles_zero_and_normal_values() {
    assert_eq!(cache_hit_ratio_pct(0, 0), 0.0);
    assert_eq!(cache_hit_ratio_pct(1000, 3000), 75.0);
    assert_eq!(cache_hit_ratio_pct(250, 750), 75.0);
}

#[test]
fn objectives_for_person_measures_ecr_interventions_and_isolation() {
    let mut s = State::default();
    let t0 = Utc::now() - Duration::minutes(10);
    let t1 = t0 + Duration::minutes(2);
    let t2 = t0 + Duration::minutes(5);

    // Alice objective 1: completed autonomously with evidence + cache hits, zero interventions.
    apply(&mut s, 1, t0, task_created("t1", "r1", "alice", "th1"));
    apply(
        &mut s,
        2,
        t0,
        work_cmd(
            "w1",
            "alice",
            Some("r1"),
            "cmd1",
            0,
            1,
            WorkOp::Create { goal_ref: Some("Finish report".into()), task: Some("t1".into()), thread: Some("th1".into()), label: Label::default() },
        ),
    );
    apply(
        &mut s,
        3,
        t1,
        Ev::ModelReply(ModelReplyPayload {
            run: "r1".into(),
            step: 0,
            blocks: vec![],
            state: None,
            usage: Usage { input_tokens: 200, output_tokens: 100, cache_read_tokens: 800, cache_write_tokens: 100, cost_usd: 0.015 },
            served_model: "anthropic/claude".into(),
            stop: "end_turn".into(),
        }),
    );
    apply(&mut s, 4, t1, work_cmd("w1", "alice", Some("r1"), "cmd2", 1, 2, WorkOp::Resolve { evidence_refs: vec!["art-1".into()] }));
    apply(&mut s, 5, t1, Ev::Completed { run: "r1".into(), summary: "Done".into(), view: None, spoken: None });

    // Alice objective 2: required an approval intervention before completing.
    apply(&mut s, 6, t0, task_created("t2", "r2", "alice", "th2"));
    apply(
        &mut s,
        7,
        t0,
        work_cmd(
            "w2",
            "alice",
            Some("r2"),
            "cmd3",
            0,
            1,
            WorkOp::Create { goal_ref: Some("Send mail".into()), task: Some("t2".into()), thread: Some("th2".into()), label: Label::default() },
        ),
    );
    apply(
        &mut s,
        8,
        t1,
        Ev::Item {
            id: "it1".into(),
            item_kind: "approval".into(),
            task: Some("t2".into()),
            run: Some("r2".into()),
            person: "alice".into(),
            summary: "Approve send".into(),
            details: json!({}),
        },
    );
    apply(&mut s, 9, t1, Ev::ItemResolved { id: "it1".into(), decision: "allow".into(), scope: Some("once".into()), text: None });
    apply(&mut s, 10, t2, work_cmd("w2", "alice", Some("r2"), "cmd4", 1, 2, WorkOp::Resolve { evidence_refs: vec!["msg-1".into()] }));
    apply(&mut s, 11, t2, Ev::Completed { run: "r2".into(), summary: "Sent".into(), view: None, spoken: None });

    // Bob's objective must never appear in Alice's telemetry.
    apply(
        &mut s,
        12,
        t0,
        work_cmd("w-bob", "bob", None, "cmd-bob", 0, 1, WorkOp::Create { goal_ref: Some("Bob secret".into()), task: None, thread: None, label: Label::default() }),
    );

    let alice = objectives_for_person(&s, "alice", t2);
    assert_eq!(alice.total_objectives, 2);
    assert_eq!(alice.completed_objectives, 2);
    assert_eq!(alice.autonomous_completed_objectives, 1);
    assert_eq!(alice.ecr_pct, 50.0);
    assert_eq!(alice.total_interventions, 1);
    assert_eq!(alice.cache_read_tokens, 800);
    assert_eq!(alice.cache_hit_ratio_pct, 80.0);
    assert_eq!(alice.false_stop_count, 0);
    assert!(alice.objectives.iter().all(|o| o.id != "w-bob"));

    let win = aggregate_for_window(&s, t0 - Duration::minutes(1), t2 + Duration::minutes(1), t2);
    assert_eq!(win.objectives_total, 3);
    assert_eq!(win.objectives_completed, 2);
    assert_eq!(win.objectives_autonomous_completed, 1);
    assert_eq!(win.cache_read_tokens, 800);
    assert_eq!(win.cache_hit_ratio_pct, 80.0);
}
