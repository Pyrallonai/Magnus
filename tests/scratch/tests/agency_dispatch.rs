//! Agency acceptance suite: unified disposition & execution bounds (R01–R03).
//! - R01: Direct chat answers commit once without requiring tool calls or nudges.
//! - R02: Nonterminal task text never auto-completes a task and never injects
//!   corrective prose; consecutive unproductive replies terminate cleanly at the
//!   bounded `max_consecutive_unproductive_responses` limit.
//! - R03: Explicit `task_complete` with text deliverable succeeds without extra
//!   contracts, plans, or work_status calls.

use magnus_invariants::*;
use serde_json::json;

/// R02: Plain text on an assigned task never completes the task and never
/// receives developer-authored corrective prose; at the bound (3) the attempt
/// terminates cleanly as failed (`limit:max_consecutive_unproductive_responses`).
#[tokio::test(flavor = "multi_thread")]
async fn r02_nonterminal_task_text_never_completes_or_nudges_and_terminates_at_bound() {
    let model = FakeModel::start(script(|c| async move {
        if c.offered_tools().iter().any(|t| t == "task_complete") {
            return Reply::Text(format!("Thinking through step {}", c.turn()));
        }
        Reply::Text("Direct chat reply.".into())
    }))
    .await;

    let app = TestServer::start(Spec::default(), &model).await;
    let alice = app.api("alice");

    // 1. Direct chat answer still completes in 1 call with zero tools.
    let (st, v) = alice.post("/v1/chat", json!({ "text": "Hello" })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let chat_done = alice.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(chat_done["status"], "completed", "{chat_done}");

    // 2. Assigned task with consecutive plain-text replies never auto-completes,
    // receives zero corrective prose, and terminates at the default bound (3).
    let task_id = alice.submit("Produce the quarterly compliance summary.").await;
    let settled = alice.wait_settled(&task_id).await;
    assert_eq!(settled["status"], "failed", "plain text must never auto-complete a task: {settled}");

    let task_reqs: Vec<Conversation> = model.requests().into_iter().filter(|c| c.offered_tools().iter().any(|t| t == "task_complete")).collect();
    assert_eq!(task_reqs.len(), 3, "must stop at max_consecutive_unproductive_responses=3: got {}", task_reqs.len());
    for req in &task_reqs {
        let joined = req.text().to_lowercase();
        assert!(!joined.contains("call task_complete"), "must never inject corrective prose: {joined}");
        assert!(!joined.contains("work_status"), "retired work_status must never appear: {joined}");
        assert!(!joined.contains("task_contract"), "retired task_contract must never appear: {joined}");
    }
}

/// R03: Explicit `task_complete` with text-only deliverable completes on turn 0
/// with no contract, no plan, and no work_status call.
#[tokio::test(flavor = "multi_thread")]
async fn r03_explicit_text_deliverable_completes_without_ceremony() {
    let model = FakeModel::start(steps(vec![complete("All 3 compliance sections verified.")])).await;
    let app = TestServer::start(Spec::default(), &model).await;
    let alice = app.api("alice");

    let task_id = alice.submit("Summarize compliance status.").await;
    let settled = alice.wait_settled(&task_id).await;
    assert_eq!(settled["status"], "completed", "{settled}");
    assert_eq!(settled["summary"], "All 3 compliance sections verified.");
}
