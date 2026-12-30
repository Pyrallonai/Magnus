//! Unified attempt disposition reducer (Autonomous execution and recovery §2).
//!
//! Every model reply, `task_complete`, `task_fail`, direct chat answer,
//! review quiet yield, truncation, refusal, and unproductive-response limit
//! converges through one typed `Disposition` and one checked atomic commit.
//! Plain text on an assigned task never completes or closes the task and
//! never injects corrective prose.

use crate::commit::WriteOutcome;
use crate::events::Ev;
use crate::kernel::{CheckedPlan, Kernel};
use crate::run::agent_loop::Flow;
use crate::run::kind::RunKind;
use crate::state::Run;
use anyhow::Result;
use magnus_adapter_proto::{Block, StopReason};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Default maximum consecutive non-terminal replies on an assigned task with
/// no tool call, new operational evidence, or `max_tokens` continuation.
pub const DEFAULT_MAX_CONSECUTIVE_UNPRODUCTIVE_RESPONSES: usize = 3;

/// Hard ceiling for configured `max_consecutive_unproductive_responses`.
pub const MAX_CONSECUTIVE_UNPRODUCTIVE_RESPONSES_CEILING: usize = 20;

/// Durable identity for one execution attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptKey {
    pub owner: String,
    pub task_id: String,
    pub run_id: String,
    pub attempt_generation: u32,
}

impl AttemptKey {
    pub(crate) fn for_run(run: &Run) -> Self {
        Self { owner: run.person.clone(), task_id: run.task.clone(), run_id: run.id.clone(), attempt_generation: run.replies.len() as u32 }
    }

    pub(crate) fn receipt_token(&self) -> String {
        format!("{}:{}:{}:{}", self.owner, self.task_id, self.run_id, self.attempt_generation)
    }
}

/// Durable identity for one logical operation across retries and children.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperationKey {
    pub owner: String,
    pub target_id: String,
    pub logical_operation_id: String,
}

impl OperationKey {
    pub(crate) fn new(owner: impl Into<String>, target_id: impl Into<String>, logical_operation_id: impl Into<String>) -> Self {
        Self { owner: owner.into(), target_id: target_id.into(), logical_operation_id: logical_operation_id.into() }
    }

    pub(crate) fn canonical(&self) -> String {
        format!("{}:{}:{}", self.owner, self.target_id, self.logical_operation_id)
    }
}

/// Verified structured payload for an explicit `task_complete` result.
#[derive(Clone, Debug)]
pub struct ResultEnvelope {
    pub deliverable: Value,
    pub summary: String,
    pub spoken: Option<String>,
    pub sources: Vec<crate::evidence::Source>,
    pub output_refs: Vec<String>,
    pub read_back_mismatches: Vec<String>,
}

/// Unified typed disposition of a single inference or terminal tool call.
#[derive(Clone, Debug)]
pub enum Disposition {
    /// Ordinary direct chat answer: stream and commit once.
    TurnEnded { answer: String },
    /// Non-terminal step: save reply and continue within allowance.
    Progress { retain_prefix: bool },
    /// Review or initiative quiet end with valid `EndTurn` stop.
    Yielded { summary: String },
    /// Explicit `task_complete` result envelope.
    Result(Box<ResultEnvelope>),
    /// Unsuccessful attempt (`task_fail`, refusal, transport failure, unknown stop).
    AttemptFailed { reason: String, by: String, stop_raw: Option<String> },
    /// Attempt hit an operational bound (e.g. consecutive unproductive responses).
    Limited { code: String, reason: String },
    /// Cancelled attempt.
    Cancelled,
}

/// Strip partial `Block::ToolCall` entries when the provider stopped with
/// truncation (`MaxTokens`) or refusal (`Refusal`) so malformed/partial tool
/// payloads never execute.
pub(crate) fn sanitize_reply_blocks(blocks: Vec<Block>, stop_raw: &str) -> Vec<Block> {
    match StopReason::normalize(stop_raw) {
        StopReason::MaxTokens | StopReason::Refusal => blocks.into_iter().filter(|b| !matches!(b, Block::ToolCall { .. })).collect(),
        _ => blocks,
    }
}

/// Count trailing non-terminal replies in `run.replies` that carried no tool
/// call and were not `MaxTokens` continuations. Changed wording does not reset
/// this counter.
pub(crate) fn consecutive_unproductive_responses(run: &Run) -> usize {
    let mut count = 0usize;
    for reply in run.replies.iter().rev() {
        if !reply.calls().is_empty() {
            break;
        }
        if StopReason::normalize(&reply.stop) == StopReason::MaxTokens {
            break;
        }
        count += 1;
    }
    count
}

/// Classify a newly committed model reply into one typed `Disposition`.
///
/// Pure function over run kind, normalized stop reason, tool call presence,
/// text answer, and trailing unproductive count (including this reply).
pub(crate) fn classify_model_reply(kind: RunKind, stop_raw: &str, has_call: bool, answer: String, unproductive_after_reply: usize, max_unproductive: usize) -> Disposition {
    let stop = StopReason::normalize(stop_raw);
    match stop {
        StopReason::Refusal => {
            return Disposition::AttemptFailed { reason: format!("provider refused generation (stop={stop_raw})"), by: "kernel".into(), stop_raw: Some(stop_raw.to_string()) };
        }
        StopReason::Cancelled => return Disposition::Cancelled,
        StopReason::TransportFailure => {
            return Disposition::AttemptFailed { reason: format!("provider transport failure (stop={stop_raw})"), by: "kernel".into(), stop_raw: Some(stop_raw.to_string()) };
        }
        StopReason::MaxTokens => {
            // Partial tool calls were already stripped; retain prefix and continue within allowance.
            return Disposition::Progress { retain_prefix: true };
        }
        _ => {}
    }

    if has_call {
        return Disposition::Progress { retain_prefix: false };
    }

    if kind.is_chat_turn() {
        return match stop {
            StopReason::EndTurn => Disposition::TurnEnded { answer },
            _ => Disposition::AttemptFailed {
                reason: format!("model stopped without a valid turn end (stop={stop_raw})"),
                by: "kernel".into(),
                stop_raw: Some(stop_raw.to_string()),
            },
        };
    }

    if kind == RunKind::Review {
        // An empty transport response, truncation, refusal, or unknown stop never qualifies as a quiet yield.
        return match stop {
            StopReason::EndTurn => Disposition::Yielded { summary: answer },
            _ => Disposition::AttemptFailed { reason: format!("review ended with non-terminal stop (stop={stop_raw})"), by: "kernel".into(), stop_raw: Some(stop_raw.to_string()) },
        };
    }

    // Assigned tasks, scheduled occurrences, autonomous child tasks, and sub-agents:
    // plain text / plans / promises / empty output / unknown stops never complete the task
    // and never inject corrective prose.
    let bound = max_unproductive.max(1);
    if unproductive_after_reply >= bound {
        Disposition::Limited {
            code: "max_consecutive_unproductive_responses".into(),
            reason: format!("attempt ended incomplete after {unproductive_after_reply} consecutive non-terminal replies without operational progress (last stop={stop_raw})"),
        }
    } else {
        Disposition::Progress { retain_prefix: false }
    }
}

/// Build atomic `DeliverySettled` events for any active delivery leases bound
/// to `run_id` inside the same checked terminal commit.
pub(crate) fn build_atomic_settlement_events(s: &crate::state::State, run_id: &str, mark_covered: bool) -> Vec<(String, Ev)> {
    build_atomic_settlement_events_with_outputs(s, run_id, mark_covered, &[])
}

pub(crate) fn build_atomic_settlement_events_with_outputs(s: &crate::state::State, run_id: &str, mark_covered: bool, output_refs: &[String]) -> Vec<(String, Ev)> {
    let mut evs = Vec::new();
    let Some(run) = s.runs.get(run_id) else { return evs };
    let mut grouped: BTreeMap<(String, String, u64), Vec<String>> = BTreeMap::new();
    for item in s.attention.claimed_for_run(run_id) {
        let Some(ref claim_id) = item.claim_id else { continue };
        grouped.entry((claim_id.clone(), item.owner.clone(), item.claim_generation)).or_default().push(item.link_id.clone());
    }
    for ((claim_id, owner, generation), mut active_links) in grouped {
        if active_links.is_empty() {
            continue;
        }
        active_links.sort();
        let (covered_link_ids, uncovered_link_ids) = if mark_covered { (active_links, Vec::new()) } else { (Vec::new(), active_links) };
        let attempt_key = AttemptKey::for_run(run);
        let receipt_kind = if mark_covered { format!("run_completed:{}", attempt_key.receipt_token()) } else { format!("run_uncovered:{}", attempt_key.receipt_token()) };
        evs.push((
            "kernel".into(),
            Ev::Attention(crate::attention::Change::DeliverySettled { v: 1, owner, claim_id, generation, covered_link_ids, uncovered_link_ids, receipt_kind }),
        ));
    }
    evs.extend(crate::open_work::branches::branch_completion_events(s, run_id, mark_covered, output_refs));
    evs
}

impl Kernel {
    /// Commit a typed `Disposition` through the single checked writer (`try_emit_all`).
    ///
    /// Rejects conflicting second terminal dispositions once `run.status.terminal()`,
    /// commits evidence + terminal run status + delivery settlement in one atomic batch,
    /// and executes post-stop hooks (`on_stop`, `share_at_end`, `after_end`).
    pub(crate) async fn commit_disposition(self: &Arc<Self>, run: &Run, disp: Disposition, call_id: Option<&str>) -> Result<Flow> {
        let rid = run.id.clone();
        let op_key = OperationKey::new(&run.person, &run.task, call_id.unwrap_or(&run.id));
        match disp {
            Disposition::Progress { retain_prefix } => {
                if retain_prefix {
                    tracing::debug!(run = %rid, op = %op_key.canonical(), "retaining truncated reply prefix for continuation");
                }
                Ok(Flow::Continue)
            }

            Disposition::TurnEnded { answer } => {
                let latest = self.read(|s| s.runs.get(&rid).cloned()).unwrap_or_else(|| run.clone());
                let unfinished = self.unfinished_chat_actions(&latest);
                let server_turn = self.run_kind(&rid).server_turn();
                let notice = if !unfinished.is_empty() && !server_turn {
                    Some(self.notice_of(&latest, format!("Not done: {}", self.title_of(&latest).await), json!({ "reason": "chat_action_failed", "evidence": unfinished })))
                } else {
                    None
                };
                let rid_c = rid.clone();
                let shown = latest.shown();
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs = vec![("kernel".into(), Ev::Completed { run: rid_c.clone(), summary: answer.clone(), view: shown.clone(), spoken: None })];
                        if let Some(n) = notice.clone() {
                            evs.push(("kernel".into(), n));
                        }
                        evs.extend(build_atomic_settlement_events(s, &rid_c, true));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    Box::pin(self.share_at_end(&latest)).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }

            Disposition::Yielded { summary } => {
                let rid_c = rid.clone();
                let shown = run.shown();
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs = vec![("kernel".into(), Ev::Completed { run: rid_c.clone(), summary: summary.clone(), view: shown.clone(), spoken: None })];
                        evs.extend(build_atomic_settlement_events(s, &rid_c, true));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }

            Disposition::Result(env) => {
                let said = if env.read_back_mismatches.is_empty() {
                    "Completed. The result records receipts and read-backs from the event log.".to_string()
                } else {
                    format!("Completed. Unresolved read-back mismatch recorded for: {}.", env.read_back_mismatches.join(", "))
                };
                let result_data = json!({
                    "operation_key": op_key.canonical(),
                    "output_refs": env.output_refs,
                    "read_back_mismatches": env.read_back_mismatches,
                });
                let rid_c = rid.clone();
                let call_s = call_id.map(String::from);
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs: Vec<(String, Ev)> = Vec::new();
                        if let Some(cid) = &call_s {
                            evs.push((
                                "kernel".into(),
                                Ev::ToolResult {
                                    run: rid_c.clone(),
                                    call_id: cid.clone(),
                                    key: None,
                                    status: "done".into(),
                                    text: said.clone(),
                                    is_error: false,
                                    label: crate::tools::Label::PRINCIPAL,
                                    data: Some(result_data.clone()),
                                    sources: vec![],
                                    check: false,
                                },
                            ));
                        }
                        if !env.sources.is_empty() {
                            evs.push(("model".into(), Ev::Evidence(crate::evidence::Change::Sources { run: rid_c.clone(), sources: env.sources.clone() })));
                        }
                        evs.push((
                            "kernel".into(),
                            Ev::Completed { run: rid_c.clone(), summary: env.summary.clone(), view: Some(env.deliverable.clone()), spoken: env.spoken.clone() },
                        ));
                        evs.extend(build_atomic_settlement_events_with_outputs(s, &rid_c, true, &env.output_refs));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }

            Disposition::AttemptFailed { reason, by, stop_raw } => {
                let kind = self.run_kind(&rid);
                let notify = !kind.is_background() && !self.read(|s| s.outcome_return(&rid)).is_some_and(|o| o.replaces_notice());
                let notice = if notify {
                    let title = self.title_of(run).await;
                    Some(self.notice_of(run, format!("Attempt failed: {title}"), json!({ "reason": reason, "stop": stop_raw, "last_results": self.last_results(run) })))
                } else {
                    None
                };
                let rid_c = rid.clone();
                let call_s = call_id.map(String::from);
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs: Vec<(String, Ev)> = Vec::new();
                        if let Some(cid) = &call_s {
                            evs.push((
                                "kernel".into(),
                                Ev::ToolResult {
                                    run: rid_c.clone(),
                                    call_id: cid.clone(),
                                    key: None,
                                    status: "done".into(),
                                    text: "Recorded.".into(),
                                    is_error: false,
                                    label: crate::tools::Label::PRINCIPAL,
                                    data: None,
                                    sources: vec![],
                                    check: false,
                                },
                            ));
                        }
                        evs.push(("kernel".into(), Ev::Failed { run: rid_c.clone(), reason: reason.clone(), by: by.clone() }));
                        if let Some(n) = notice.clone() {
                            evs.push(("kernel".into(), n));
                        }
                        evs.extend(build_atomic_settlement_events(s, &rid_c, false));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }

            Disposition::Limited { code, reason } => {
                let kind = self.run_kind(&rid);
                let notify = !kind.is_background() && !self.read(|s| s.outcome_return(&rid)).is_some_and(|o| o.replaces_notice());
                let notice = if notify {
                    let title = self.title_of(run).await;
                    Some(self.notice_of(run, format!("Attempt incomplete ({code}): {title}"), json!({ "code": code, "reason": reason })))
                } else {
                    None
                };
                let rid_c = rid.clone();
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs = vec![("kernel".into(), Ev::Failed { run: rid_c.clone(), reason: reason.clone(), by: format!("limit:{code}") })];
                        if let Some(n) = notice.clone() {
                            evs.push(("kernel".into(), n));
                        }
                        evs.extend(build_atomic_settlement_events(s, &rid_c, false));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }

            Disposition::Cancelled => {
                let rid_c = rid.clone();
                let out = self
                    .try_emit_all::<bool, &'static str>(move |s| {
                        let Some(cur) = s.runs.get(&rid_c) else { return CheckedPlan::Conflict("run missing") };
                        if cur.status.terminal() {
                            return CheckedPlan::Replay(false);
                        }
                        let mut evs = vec![("kernel".into(), Ev::Cancelled { run: rid_c.clone(), source: None, turn: None })];
                        evs.extend(build_atomic_settlement_events(s, &rid_c, false));
                        CheckedPlan::Emit(evs, true)
                    })
                    .await?;
                if matches!(out, WriteOutcome::Committed { receipt: true, .. }) {
                    self.on_stop(&rid, true).await;
                    self.after_end(&rid);
                }
                Ok(Flow::Stop)
            }
        }
    }
}

#[cfg(test)]
#[path = "disposition_tests.rs"]
mod tests;
