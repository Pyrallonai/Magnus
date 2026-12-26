//! Tests for Change 3 (R07–R09): per-operation limits without whole-run
//! suspension, unrelated tool independence, and unified staged dispatch bounds.

use super::*;
use crate::boundary::{Action, Issuer};
use crate::events::RunConfig;
use crate::state::work::{Reply, ResultRec, Run, Status};
use magnus_adapter_proto::Block;
use serde_json::json;

fn blank_run() -> Run {
    let cfg: RunConfig = serde_json::from_value(json!({
        "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1024,
        "budget": { "max_model_calls": 10, "max_actions": 10, "max_usd": 2.0 },
        "verifier": false, "instructions": "", "harness": ""
    }))
    .unwrap();
    let now = Utc::now();
    Run {
        id: "r_lim".into(),
        task: "t_lim".into(),
        person: "mo".into(),
        config: cfg,
        status: Status::Running,
        reason: None,
        replies: vec![],
        results: Default::default(),
        notices: vec![],
        frames: vec![],
        contract: None,
        contract_version: 0,
        work_started: false,
        contract_frozen: None,
        contract_taint: (false, false),
        contract_approved_by: None,
        verified: Default::default(),
        reviewed: 0,
        untrusted: false,
        private: false,
        outside: false,
        private_from: Default::default(),
        read_private: false,
        model_calls: 0,
        aux_calls: 0,
        actions: 0,
        usd: 0.0,
        sub_usd: 0.0,
        intents: Default::default(),
        wait_until: None,
        summary: None,
        outputs: vec![],
        last_seq: 0,
        experiment: None,
        plan: None,
        plan_version: 0,
        outcome_view: None,
        spoken: None,
        grades: vec![],
        created_at: now,
        ended_at: None,
        first_stop: None,
        last_at: now,
        decisions: vec![],
        suspensions: vec![],
        tokens: Default::default(),
        model_errors: 0,
        checks_failed: 0,
        waiting_item: None,
        cuts: vec![],
        lost_since: 0,
        escalated: None,
        past_grant: false,
        personal: false,
        auto_reasoning: None,
    }
}

fn push_call(run: &mut Run, step: u32, cid: &str, tool: &str, input: Value, text: &str, is_error: bool) {
    run.replies.push(Reply { step, seq: step as i64, blocks: vec![Block::ToolCall { id: cid.into(), name: tool.into(), input }], state: None, stop: "tool_use".into() });
    run.results.insert(cid.into(), ResultRec { seq: step as i64, text: text.into(), is_error, status: if is_error { "failed" } else { "done" }.into(), data: None });
}

#[test]
fn r07_unchanged_reads_return_cached_receipt_and_alternating_or_failing_ops_never_block_unrelated_ops() {
    let now = Utc::now();

    // 1. 4 identical unchanged reads return ReturnCachedReceipt (no suspension), unrelated read stays Allow.
    let mut r1 = blank_run();
    for i in 0..4 {
        push_call(&mut r1, i, &format!("c{i}"), "web_fetch", json!({ "url": "https://a.test" }), "same body", false);
    }
    let repeat_read =
        Action { run: "r_lim".into(), call_id: "c4".into(), step_id: "s4.0".into(), tool: "web_fetch".into(), input: json!({ "url": "https://a.test" }), issuer: Issuer::Model };
    match evaluate_operation_limit(&r1, &repeat_read, Risk::Read, now) {
        OperationLimitDecision::ReturnCachedReceipt { receipt, prior_text, .. } => {
            assert_eq!(receipt.code, "unchanged_read_receipt");
            assert_eq!(receipt.attempt_count, 4);
            assert_eq!(prior_text, "same body");
            // Recording the 5th cached receipt (with its footer) must NOT break caching on the 6th call.
            let cached_text = format!("{prior_text}\n[cached receipt: unchanged read attempt 4; evidence=call:c3]");
            push_call(&mut r1, 4, "c4", "web_fetch", json!({ "url": "https://a.test" }), &cached_text, false);
            r1.results.get_mut("c4").unwrap().data = Some(json!({ "limit_receipt": receipt.to_value() }));
        }
        other => panic!("expected ReturnCachedReceipt, got {other:?}"),
    }
    let repeat_read_6 =
        Action { run: "r_lim".into(), call_id: "c5".into(), step_id: "s5.0".into(), tool: "web_fetch".into(), input: json!({ "url": "https://a.test" }), issuer: Issuer::Model };
    match evaluate_operation_limit(&r1, &repeat_read_6, Risk::Read, now) {
        OperationLimitDecision::ReturnCachedReceipt { receipt, prior_text, .. } => {
            assert_eq!(receipt.code, "unchanged_read_receipt");
            assert_eq!(receipt.attempt_count, 5);
            assert_eq!(prior_text, "same body");
            assert_eq!(receipt.evidence_ref.as_deref(), Some("call:c3"));
        }
        other => panic!("6th identical read must stay cached, got {other:?}"),
    }
    let other_read =
        Action { run: "r_lim".into(), call_id: "c6".into(), step_id: "s5.1".into(), tool: "web_fetch".into(), input: json!({ "url": "https://b.test" }), issuer: Issuer::Model };
    assert!(matches!(evaluate_operation_limit(&r1, &other_read, Risk::Read, now), OperationLimitDecision::Allow));

    // 2. 6 alternating unchanged calls limit ONLY A and B; unrelated C remains Allow.
    let mut r2 = blank_run();
    for i in 0..6 {
        let (tool, url, body) = if i % 2 == 0 { ("web_fetch", "https://a.test", "A") } else { ("web_fetch", "https://b.test", "B") };
        push_call(&mut r2, i, &format!("a{i}"), tool, json!({ "url": url }), body, false);
    }
    let alt_a =
        Action { run: "r_lim".into(), call_id: "a6".into(), step_id: "s6.0".into(), tool: "web_fetch".into(), input: json!({ "url": "https://a.test" }), issuer: Issuer::Model };
    assert!(matches!(
        evaluate_operation_limit(&r2, &alt_a, Risk::Read, now),
        OperationLimitDecision::LimitOperation { ref receipt } if receipt.code == "alternating_operation_limit"
    ));
    let unrelated_c =
        Action { run: "r_lim".into(), call_id: "a7".into(), step_id: "s6.1".into(), tool: "web_search".into(), input: json!({ "query": "fresh" }), issuer: Issuer::Model };
    assert!(matches!(evaluate_operation_limit(&r2, &unrelated_c, Risk::Read, now), OperationLimitDecision::Allow));

    // 3. 4 consecutive failures of one op enter bounded backoff; another op stays Allow.
    let mut r3 = blank_run();
    for i in 0..4 {
        push_call(&mut r3, i, &format!("f{i}"), "web_fetch", json!({ "url": "https://down.test" }), "503 unavailable", true);
    }
    let fail_again =
        Action { run: "r_lim".into(), call_id: "f4".into(), step_id: "s4.0".into(), tool: "web_fetch".into(), input: json!({ "url": "https://down.test" }), issuer: Issuer::Model };
    match evaluate_operation_limit(&r3, &fail_again, Risk::Read, now) {
        OperationLimitDecision::LimitOperation { receipt } => {
            assert_eq!(receipt.code, "operation_failure_limit");
            assert!(receipt.retryable);
            assert!(receipt.retry_at.is_some());
            assert_eq!(receipt.attempt_count, 4);
        }
        other => panic!("expected LimitOperation, got {other:?}"),
    }
    assert!(matches!(evaluate_operation_limit(&r3, &unrelated_c, Risk::Read, now), OperationLimitDecision::Allow));
}
