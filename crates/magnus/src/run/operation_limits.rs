//! Per-operation repetition and failure limits (Autonomous execution and
//! recovery §3 / Change 3).
//!
//! Replaces whole-run `when_lost` suspension, context resets, and model swaps.
//! Distinguishes repeat keys (tool + canonical input) from logical operation
//! keys so:
//! - Repeated unchanged read calls (`>= 4`) return the fresh cached receipt
//!   without re-calling the provider or blocking other work.
//! - Alternating unchanged calls (`>= 6`) limit ONLY those alternating
//!   operations while unrelated tools remain runnable.
//! - Consecutive failures of the same operation (`>= 4`) enter bounded backoff
//!   and return a factual structured receipt (`operation_id`, `code`,
//!   `effect_state`, `retryable`, `retry_at`, `attempt_count`, `rule_ref`,
//!   `evidence_ref`) without suspending unrelated branches or injecting advice.

use crate::boundary::Action;
use crate::run::disposition::OperationKey;
use crate::state::Run;
use crate::tools::Risk;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum identical unchanged reads before returning the prior receipt directly.
pub const MAX_UNCHANGED_READ_REPEAT_COUNT: usize = 4;

/// Maximum alternating unchanged calls before limiting those specific operations.
pub const MAX_ALTERNATING_UNCHANGED_CALL_COUNT: usize = 6;

/// Maximum consecutive failures of one logical operation before bounded backoff.
pub const MAX_SAME_OPERATION_FAILURE_COUNT: usize = 4;

/// Base backoff duration (seconds) after an operation hits its failure bound.
pub const OPERATION_BACKOFF_BASE_SECS: i64 = 15;

/// Ceiling backoff duration (seconds) for repeated operation failures.
pub const OPERATION_BACKOFF_MAX_SECS: i64 = 300;

/// Factual structured receipt returned when an operation hits a local bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationLimitReceipt {
    pub operation_id: String,
    pub code: String,
    pub effect_state: String,
    pub retryable: bool,
    pub retry_at: Option<DateTime<Utc>>,
    pub attempt_count: usize,
    pub rule_ref: String,
    pub evidence_ref: Option<String>,
}

impl OperationLimitReceipt {
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "operation_id": self.operation_id,
            "code": self.code,
            "effect_state": self.effect_state,
            "retryable": self.retryable,
            "retry_at": self.retry_at.map(|t| t.to_rfc3339()),
            "attempt_count": self.attempt_count,
            "rule_ref": self.rule_ref,
            "evidence_ref": self.evidence_ref,
        })
    }
}

/// Decision for a single candidate tool invocation.
#[derive(Clone, Debug)]
pub enum OperationLimitDecision {
    /// Proceed with normal boundary execution.
    Allow,
    /// Identical read repeated with unchanged output: return prior receipt directly.
    ReturnCachedReceipt { receipt: OperationLimitReceipt, prior_text: String, prior_data: Option<Value> },
    /// Specific operation hit its failure or alternation limit; other operations stay allowed.
    LimitOperation { receipt: OperationLimitReceipt },
}

#[derive(Clone)]
struct RecordedCall {
    call_id: String,
    tool: String,
    input: Value,
    result_text: String,
    result_data: Option<Value>,
    is_error: bool,
}

fn repeat_key_eq(tool_a: &str, input_a: &Value, tool_b: &str, input_b: &Value) -> bool {
    tool_a == tool_b && input_a == input_b
}

fn collect_calls(run: &Run) -> Vec<RecordedCall> {
    let mut calls = Vec::new();
    for reply in &run.replies {
        for c in reply.calls() {
            if crate::tools::RECORDS.contains(&c.shown()) {
                continue;
            }
            let Some(res) = run.results.get(&c.id) else { continue };
            calls.push(RecordedCall {
                call_id: c.id.clone(),
                tool: c.shown().to_string(),
                input: c.input().cloned().unwrap_or_default(),
                result_text: res.text.clone(),
                result_data: res.data.clone(),
                is_error: res.is_error,
            });
        }
    }
    calls
}

/// Compute bounded exponential backoff duration for failure count `attempts`.
pub fn failure_backoff_secs(attempts: usize) -> i64 {
    let exp = attempts.saturating_sub(MAX_SAME_OPERATION_FAILURE_COUNT).min(5) as u32;
    OPERATION_BACKOFF_BASE_SECS.saturating_mul(1_i64 << exp).min(OPERATION_BACKOFF_MAX_SECS)
}

/// Evaluate per-operation limits for `action` against `run`'s recorded history.
pub(crate) fn evaluate_operation_limit(run: &Run, action: &Action, risk: Risk, now: DateTime<Utc>) -> OperationLimitDecision {
    let calls = collect_calls(run);
    if calls.is_empty() {
        return OperationLimitDecision::Allow;
    }
    let op_key = OperationKey::new(&run.person, &run.task, format!("{}:{}", action.tool, action.call_id));
    let op_id = op_key.canonical();

    // 1. Consecutive same-operation failure bound (>= 4 failures -> bounded backoff for this operation only).
    let failure_streak = calls.iter().rev().take_while(|c| c.is_error && repeat_key_eq(&c.tool, &c.input, &action.tool, &action.input)).count();
    if failure_streak >= MAX_SAME_OPERATION_FAILURE_COUNT {
        let last_call = calls.iter().rev().find(|c| repeat_key_eq(&c.tool, &c.input, &action.tool, &action.input));
        let wait_secs = failure_backoff_secs(failure_streak);
        let receipt = OperationLimitReceipt {
            operation_id: op_id,
            code: "operation_failure_limit".into(),
            effect_state: if risk == Risk::Read { "no_effect".into() } else { "unconfirmed".into() },
            retryable: true,
            retry_at: Some(now + Duration::seconds(wait_secs)),
            attempt_count: failure_streak,
            rule_ref: "operation_limits.max_same_operation_failures".into(),
            evidence_ref: last_call.map(|c| format!("call:{}", c.call_id)),
        };
        return OperationLimitDecision::LimitOperation { receipt };
    }

    // 2. Unchanged identical read repeat (>= 4 identical reads with identical non-error result -> return fresh receipt).
    if risk == Risk::Read {
        let same_reads: Vec<&RecordedCall> = calls.iter().rev().take_while(|c| !c.is_error && repeat_key_eq(&c.tool, &c.input, &action.tool, &action.input)).collect();
        if same_reads.len() >= MAX_UNCHANGED_READ_REPEAT_COUNT {
            fn base_text(c: &RecordedCall) -> &str {
                c.result_text.split("\n[cached receipt: ").next().unwrap_or(&c.result_text)
            }
            let newest_base = base_text(same_reads[0]);
            let unchanged = same_reads.iter().take(MAX_UNCHANGED_READ_REPEAT_COUNT).all(|c| base_text(c) == newest_base);
            if unchanged {
                let real_source = same_reads.iter().find(|c| c.result_data.as_ref().and_then(|d| d.get("limit_receipt")).is_none()).copied().unwrap_or(same_reads[0]);
                let receipt = OperationLimitReceipt {
                    operation_id: op_id,
                    code: "unchanged_read_receipt".into(),
                    effect_state: "read_only".into(),
                    retryable: true,
                    retry_at: None,
                    attempt_count: same_reads.len(),
                    rule_ref: "operation_limits.max_unchanged_read_repeats".into(),
                    evidence_ref: Some(format!("call:{}", real_source.call_id)),
                };
                return OperationLimitDecision::ReturnCachedReceipt { receipt, prior_text: base_text(real_source).to_string(), prior_data: real_source.result_data.clone() };
            }
        }
    }

    // 3. Alternating unchanged pair (>= 6 calls A,B,A,B,A,B -> limit ONLY A and B; unrelated C stays allowed).
    if calls.len() >= MAX_ALTERNATING_UNCHANGED_CALL_COUNT {
        let tail = &calls[calls.len() - MAX_ALTERNATING_UNCHANGED_CALL_COUNT..];
        let a = &tail[0];
        let b = &tail[1];
        let distinct = !repeat_key_eq(&a.tool, &a.input, &b.tool, &b.input);
        let alternating = distinct
            && tail.iter().enumerate().all(|(i, c)| {
                let expected = if i % 2 == 0 { a } else { b };
                repeat_key_eq(&c.tool, &c.input, &expected.tool, &expected.input) && c.result_text == expected.result_text && c.is_error == expected.is_error
            });
        if alternating && (repeat_key_eq(&action.tool, &action.input, &a.tool, &a.input) || repeat_key_eq(&action.tool, &action.input, &b.tool, &b.input)) {
            let receipt = OperationLimitReceipt {
                operation_id: op_id,
                code: "alternating_operation_limit".into(),
                effect_state: if risk == Risk::Read { "read_only".into() } else { "unchanged".into() },
                retryable: false,
                retry_at: None,
                attempt_count: MAX_ALTERNATING_UNCHANGED_CALL_COUNT,
                rule_ref: "operation_limits.max_alternating_unchanged_calls".into(),
                evidence_ref: Some(format!("call:{}", tail[tail.len() - 1].call_id)),
            };
            return OperationLimitDecision::LimitOperation { receipt };
        }
    }

    OperationLimitDecision::Allow
}

impl crate::kernel::Kernel {
    /// Enforce per-operation repetition/failure limits before network I/O.
    /// Returns `Some(Verdict)` only when this specific operation returns a
    /// cached read receipt or hits its own limit; unrelated operations stay allowed.
    pub(crate) async fn check_operation_limit(&self, run: &Run, a: &Action, f: &crate::boundary::Facts) -> anyhow::Result<Option<crate::boundary::Verdict>> {
        if a.issuer != crate::boundary::Issuer::Model {
            return Ok(None);
        }
        match evaluate_operation_limit(run, a, f.risk, Utc::now()) {
            OperationLimitDecision::Allow => Ok(None),
            OperationLimitDecision::ReturnCachedReceipt { receipt, prior_text, prior_data } => {
                let data = json!({ "limit_receipt": receipt.to_value(), "prior_data": prior_data });
                let text =
                    format!("{prior_text}\n[cached receipt: unchanged read attempt {}; evidence={}]", receipt.attempt_count, receipt.evidence_ref.as_deref().unwrap_or("none"));
                let v = self.record(a, None, crate::boundary::Record { status: "done", text, is_error: false, label: f.label, data: Some(data) }).await?;
                Ok(Some(v))
            }
            OperationLimitDecision::LimitOperation { receipt } => {
                let text = serde_json::to_string(&receipt.to_value()).unwrap_or_else(|_| receipt.code.clone());
                let v = self.record(a, None, crate::boundary::Record { status: "limited", text, is_error: true, label: f.label, data: Some(receipt.to_value()) }).await?;
                Ok(Some(v))
            }
        }
    }
}

#[cfg(test)]
#[path = "operation_limits_tests.rs"]
mod tests;
