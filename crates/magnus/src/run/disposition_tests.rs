//! Unit & regression tests for the unified disposition reducer (R01–R03).

use super::*;
use crate::events::Ev;
use crate::state::Status;
use magnus_adapter_proto::{Block, StopReason};
use serde_json::json;

#[test]
fn r01_task_non_call_replies_never_complete_and_bound_at_max_unproductive_while_chat_completes_once() {
    // Ordinary chat with valid end_turn finishes once.
    let chat_disp = classify_model_reply(RunKind::ChatTurn, "end_turn", false, "Here is the answer.".into(), 1, 3);
    assert!(matches!(chat_disp, Disposition::TurnEnded { ref answer } if answer == "Here is the answer."));

    // Unknown stop on chat does NOT complete as a normal turn.
    let chat_unk = classify_model_reply(RunKind::ChatTurn, "weird_provider_stop", false, "partial".into(), 1, 3);
    assert!(matches!(chat_unk, Disposition::AttemptFailed { .. }));

    // Assigned task returning prose, plan, empty text, or unknown stop never completes.
    let d1 = classify_model_reply(RunKind::Task, "end_turn", false, "I will check that next.".into(), 1, 3);
    assert!(matches!(d1, Disposition::Progress { retain_prefix: false }));
    let d2 = classify_model_reply(RunKind::Task, "end_turn", false, String::new(), 2, 3);
    assert!(matches!(d2, Disposition::Progress { retain_prefix: false }));
    let d3 = classify_model_reply(RunKind::Task, "mystery_stop", false, "Different words".into(), 3, 3);
    assert!(matches!(d3, Disposition::Limited { ref code, .. } if code == "max_consecutive_unproductive_responses"));

    // Review quiet yield requires valid end_turn; unknown stop fails the attempt instead of claiming quiet yield.
    assert!(matches!(classify_model_reply(RunKind::Review, "end_turn", false, String::new(), 1, 3), Disposition::Yielded { .. }));
    assert!(matches!(classify_model_reply(RunKind::Review, "mystery_stop", false, String::new(), 1, 3), Disposition::AttemptFailed { .. }));
}

#[test]
fn r03_truncation_strips_partial_tool_calls_and_stop_reason_normalizes_all_providers() {
    assert_eq!(StopReason::normalize("end_turn"), StopReason::EndTurn);
    assert_eq!(StopReason::normalize("STOP"), StopReason::EndTurn);
    assert_eq!(StopReason::normalize("tool_calls"), StopReason::ToolUse);
    assert_eq!(StopReason::normalize("max_output_tokens"), StopReason::MaxTokens);
    assert_eq!(StopReason::normalize("content_filter"), StopReason::Refusal);
    assert_eq!(StopReason::normalize("SAFETY"), StopReason::Refusal);
    assert_eq!(StopReason::normalize("unrecognized_code"), StopReason::Unknown);

    let blocks = vec![Block::Text { text: "Starting...".into() }, Block::ToolCall { id: "tc1".into(), name: "mail__send".into(), input: json!({ "partial": true }) }];
    let sanitized = sanitize_reply_blocks(blocks.clone(), "max_tokens");
    assert_eq!(sanitized.len(), 1);
    assert!(matches!(sanitized[0], Block::Text { .. }), "partial tool call must never execute after max_tokens");

    let refused = sanitize_reply_blocks(blocks.clone(), "refusal");
    assert_eq!(refused.len(), 1);

    let normal = sanitize_reply_blocks(blocks, "tool_use");
    assert_eq!(normal.len(), 2);
}

#[tokio::test]
async fn r02_r03_checked_disposition_commits_once_and_work_turn_child_inherits_unattended_limits() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let cfg = json!({
        "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 1024,
        "budget": { "max_usd": 2.0, "max_actions": 5, "max_model_calls": 5 },
        "verifier": false, "instructions": "", "harness": ""
    });
    let ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "t_disp", "run": "r_disp", "person": "mo", "text": "summarize", "config": cfg
    }))
    .unwrap();
    srv.k.emit("person:mo", ev).await.unwrap();
    let run = srv.k.read(|s| s.runs.get("r_disp").cloned()).unwrap();

    // Text-only deliverable commits cleanly without external tool calls.
    let env = ResultEnvelope {
        deliverable: json!([{ "type": "text", "text": "Plain text deliverable." }]),
        summary: "Plain text deliverable.".into(),
        spoken: None,
        sources: vec![],
        output_refs: vec![],
        read_back_mismatches: vec![],
    };
    let flow = srv.k.commit_disposition(&run, Disposition::Result(Box::new(env)), Some("c_done")).await.unwrap();
    assert!(matches!(flow, Flow::Stop));
    assert_eq!(srv.k.read(|s| s.runs["r_disp"].status), Status::Completed);

    // Conflicting second terminal disposition is rejected/replayed without overwriting Completed.
    let flow2 = srv.k.commit_disposition(&run, Disposition::AttemptFailed { reason: "late failure".into(), by: "kernel".into(), stop_raw: None }, None).await.unwrap();
    assert!(matches!(flow2, Flow::Stop));
    assert_eq!(srv.k.read(|s| s.runs["r_disp"].status), Status::Completed);

    // A child task delegated from an unattended WorkTurn inherits AutonomousTask (unattended + loop_governed).
    let wturn_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "t_wt", "run": "r_wt", "person": "mo", "text": "woken",
        "chat": { "thread": "th_wt", "turn": true }, "config": cfg
    }))
    .unwrap();
    srv.k.emit("kernel", wturn_ev).await.unwrap();
    srv.k
        .emit(
            "kernel",
            Ev::OpenWork(crate::open_work::Change::Set(Box::new(crate::open_work::Set {
                id: "work_1".into(),
                person: "mo".into(),
                run: "r_disp".into(),
                task: Some("t_disp".into()),
                thread: Some("th_wt".into()),
                status: crate::open_work::Status::Waiting,
                what: "follow up".into(),
                then: String::new(),
                waiting_from: String::new(),
                waiting_app: None,
                waiting_thread: None,
                by: None,
                label: crate::tools::Label::default(),
            }))),
        )
        .await
        .unwrap();
    srv.k
        .emit("kernel", Ev::OpenWork(crate::open_work::Change::TurnStarted { id: "work_1".into(), person: "mo".into(), run: "r_wt".into(), why: crate::open_work::Why::Replied }))
        .await
        .unwrap();
    assert_eq!(srv.k.run_kind("r_wt"), RunKind::WorkTurn);
    let wt_run = srv.k.read(|s| s.runs.get("r_wt").cloned()).unwrap();
    let wt_task = srv.k.read(|s| s.tasks.get("t_wt").cloned()).unwrap();
    let given = srv.k.task_authority(&wt_run, &wt_task, &json!({}), "k_child").await.expect("WorkTurn must be allowed to delegate child task");
    assert!(given.budget.is_some());

    let child_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "t_child", "run": "r_child", "person": "mo", "text": "follow up",
        "chat": { "thread": "th_wt", "turn": false, "from_run": "r_wt" }, "config": cfg
    }))
    .unwrap();
    srv.k.emit("chat:r_wt", child_ev).await.unwrap();
    let child_kind = srv.k.run_kind("r_child");
    assert_eq!(child_kind, RunKind::AutonomousTask);
    assert!(child_kind.unattended(), "child of WorkTurn must inherit unattended");
    assert!(child_kind.loop_governed(), "child of WorkTurn must inherit loop policy");
}
