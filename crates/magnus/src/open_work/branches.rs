//! Concurrent multi-branch objectives, lineage spend caps, and cross-channel
//! continuity for `open_work::Item` (Phase 3A & 3C).

use super::{Change, CommandApplied, Item, Status, WorkOp};
use crate::events::Ev;
use crate::kernel::{new_id, CheckedPlan, Kernel};
use crate::spend::allowance::Stop;
use crate::state::{Run, State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

/// Maximum concurrent branches tracked on a single `open_work::Item`.
pub const MAX_BRANCHES_PER_WORK: usize = 16;

/// Lifecycle state of one branch within a multi-branch objective.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BranchStatus {
    Active,
    Waiting,
    Blocked,
    Completed,
    Failed,
}

impl BranchStatus {
    pub fn open(self) -> bool {
        matches!(self, Self::Active | Self::Waiting | Self::Blocked)
    }
}

/// One independently trackable execution branch belonging to an `open_work::Item`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BranchRecord {
    pub branch_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub status: BranchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Event seq storing the erasable branch label in `public.content["what"]`.
    #[serde(skip)]
    pub(crate) label_seq: Option<i64>,
    /// Event seq storing the erasable branch failure reason in `public.content["reason"]`.
    #[serde(skip)]
    pub(crate) failure_seq: Option<i64>,
}

/// Originating chat channel metadata bound to an `open_work::Item` so inbound
/// replies and terminal outcomes stay attached to the same objective across channels.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChannelOrigin {
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default)]
    pub quiet: bool,
}

/// Clone `branches` with `label` and `failure_reason` hydrated from owner-scoped
/// recalled content (`Words`), preserving labels/reasons across restart replays.
pub(super) fn hydrated_branches(branches: &[BranchRecord], w: &super::tool::Words) -> Vec<BranchRecord> {
    branches
        .iter()
        .map(|b| {
            let mut out = b.clone();
            if let Some(label) = w.branch_labels.get(&b.branch_id).filter(|s| !s.is_empty()) {
                out.label = label.clone();
            }
            if let Some(reason) = w.branch_failures.get(&b.branch_id).filter(|s| !s.is_empty()) {
                out.failure_reason = Some(reason.clone());
            }
            out
        })
        .collect()
}

/// Derive `Item::status` accounting for concurrent branches:
/// - Any `Active` branch keeps the objective `Active` even if a sibling is `Blocked`.
/// - If no branch is `Active` and at least one is `Waiting`, the objective is `Waiting`.
/// - If no branch is `Active` or `Waiting` and at least one is `Blocked`, the objective is `NeedsYou`.
/// - Otherwise falls back to item-level blocker / active_waits rules.
pub(super) fn recompute_status_with_branches(item: &mut Item) {
    if !item.status.open() {
        return;
    }
    if !item.branches.is_empty() {
        let any_active = item.branches.iter().any(|b| b.status == BranchStatus::Active);
        let any_waiting = item.branches.iter().any(|b| b.status == BranchStatus::Waiting);
        let any_blocked = item.branches.iter().any(|b| b.status == BranchStatus::Blocked);
        if any_active {
            item.status = Status::Active;
            return;
        }
        if any_waiting {
            item.status = Status::Waiting;
            return;
        }
        if any_blocked {
            item.status = Status::NeedsYou;
            return;
        }
    }
    item.status = if item.blocker.is_some() && item.blocks_all_branches {
        Status::NeedsYou
    } else if item.active_waits > 0 && item.blocker.is_none() {
        Status::Waiting
    } else {
        Status::Active
    };
}

/// Apply a branch or channel-binding `WorkOp` to `item`. Returns `true` if handled.
pub(super) fn apply_branch_op(item: &mut Item, seq: i64, op: &WorkOp, what: &str, reason: &str) -> bool {
    match op {
        WorkOp::SpawnBranch { branch_id, task_id, run_id, budget_usd } => {
            let label = if what.trim().is_empty() { branch_id.clone() } else { what.trim().to_string() };
            if let Some(existing) = item.branches.iter_mut().find(|b| b.branch_id == *branch_id) {
                existing.label = label;
                existing.task_id = task_id.clone().or_else(|| existing.task_id.clone());
                existing.run_id = run_id.clone().or_else(|| existing.run_id.clone());
                existing.budget_usd = budget_usd.or(existing.budget_usd);
                existing.status = BranchStatus::Active;
                existing.failure_reason = None;
                existing.label_seq = Some(seq);
                existing.failure_seq = None;
            } else if item.branches.len() < MAX_BRANCHES_PER_WORK {
                item.branches.push(BranchRecord {
                    branch_id: branch_id.clone(),
                    label,
                    task_id: task_id.clone(),
                    run_id: run_id.clone(),
                    status: BranchStatus::Active,
                    blocker_request_id: None,
                    evidence_refs: Vec::new(),
                    budget_usd: *budget_usd,
                    failure_reason: None,
                    label_seq: Some(seq),
                    failure_seq: None,
                });
            }
            if let Some(rid) = run_id {
                if !item.woken_runs.iter().any(|r| r == rid) {
                    item.woken_runs.push(rid.clone());
                }
            }
            recompute_status_with_branches(item);
            true
        }
        WorkOp::CompleteBranch { branch_id, evidence_refs } => {
            if let Some(b) = item.branches.iter_mut().find(|b| b.branch_id == *branch_id) {
                b.status = BranchStatus::Completed;
                b.blocker_request_id = None;
                for r in evidence_refs {
                    if !b.evidence_refs.contains(r) {
                        b.evidence_refs.push(r.clone());
                    }
                    if !item.evidence_refs.contains(r) {
                        item.evidence_refs.push(r.clone());
                    }
                }
            }
            recompute_status_with_branches(item);
            true
        }
        WorkOp::FailBranch { branch_id } => {
            if let Some(b) = item.branches.iter_mut().find(|b| b.branch_id == *branch_id) {
                b.status = BranchStatus::Failed;
                b.blocker_request_id = None;
                b.failure_reason = (!reason.trim().is_empty()).then(|| reason.trim().to_string());
                b.failure_seq = Some(seq);
            }
            recompute_status_with_branches(item);
            true
        }
        WorkOp::SetBranchBlocker { branch_id, request_id } => {
            if let Some(b) = item.branches.iter_mut().find(|b| b.branch_id == *branch_id) {
                b.blocker_request_id = request_id.clone();
                b.status = if request_id.is_some() { BranchStatus::Blocked } else { BranchStatus::Active };
            }
            recompute_status_with_branches(item);
            true
        }
        WorkOp::SetBranchWaiting { branch_id, waiting } => {
            if let Some(b) = item.branches.iter_mut().find(|b| b.branch_id == *branch_id) {
                if b.status.open() {
                    b.status = if *waiting {
                        BranchStatus::Waiting
                    } else if b.blocker_request_id.is_some() {
                        BranchStatus::Blocked
                    } else {
                        BranchStatus::Active
                    };
                }
            }
            recompute_status_with_branches(item);
            true
        }
        WorkOp::AmendConfig { max_lineage_usd, quiet } => {
            if let Some(cap) = max_lineage_usd {
                item.max_lineage_usd = (*cap > 0.0 && cap.is_finite()).then_some(*cap);
            }
            if let Some(q) = quiet {
                if let Some(ref mut origin) = item.channel_origin {
                    origin.quiet = *q;
                } else {
                    item.channel_origin = Some(ChannelOrigin { channel: "app".into(), workspace: None, chat: None, thread: item.thread.clone(), quiet: *q });
                }
            }
            true
        }
        WorkOp::BindChannel { origin } => {
            item.channel_origin = Some(origin.clone());
            if item.thread.is_none() {
                item.thread = origin.thread.clone();
            }
            true
        }
        _ => false,
    }
}

/// Build atomic branch completion/failure + parent attention wake events inside
/// `disposition::build_atomic_settlement_events` when a branch's run terminates.
pub(crate) fn branch_completion_events(s: &State, run_id: &str, completed: bool, evidence_refs: &[String]) -> Vec<(String, Ev)> {
    let mut evs = Vec::new();
    let Some(run) = s.runs.get(run_id) else { return evs };
    for item in s.open_work.open_of(&run.person) {
        let matching: Vec<&BranchRecord> = item.branches.iter().filter(|b| b.status.open() && b.run_id.as_deref() == Some(run_id)).collect();
        if matching.is_empty() {
            continue;
        }
        let mut rev = item.revision;
        for b in matching {
            rev = rev.saturating_add(1);
            let op_name = if completed { "complete_branch" } else { "fail_branch" };
            let cmd_id = format!("branch_done:{}:{}:{run_id}", item.id, b.branch_id);
            let digest = super::command::digest_command(op_name, &json!({ "branch_id": b.branch_id, "run_id": run_id, "completed": completed }));
            let (operation, fail_reason) = if completed {
                (WorkOp::CompleteBranch { branch_id: b.branch_id.clone(), evidence_refs: evidence_refs.to_vec() }, String::new())
            } else {
                (WorkOp::FailBranch { branch_id: b.branch_id.clone() }, run.reason.clone().unwrap_or_else(|| "branch run failed".into()))
            };
            evs.push((
                "kernel".into(),
                Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                    v: 1,
                    id: item.id.clone(),
                    person: item.person.clone(),
                    run: Some(run_id.to_string()),
                    command_id: cmd_id,
                    command_digest: digest,
                    expected_revision: rev.saturating_sub(1),
                    resulting_revision: rev,
                    operation,
                    what: String::new(),
                    waiting_from: String::new(),
                    note: String::new(),
                    reason: fail_reason,
                    blocker_summary: String::new(),
                }))),
            ));
            let cause = if completed { "branch_completed" } else { "branch_failed" };
            let link = crate::attention::DeliveryLink {
                link_id: new_id("lnk"),
                source_id: format!("branch:{}:{}", b.branch_id, if completed { "done" } else { "failed" }),
                source_revision: run_id.to_string(),
                target_id: item.id.clone(),
                wait_generation: 0,
                target: None,
            };
            evs.push((
                "kernel".into(),
                Ev::Attention(crate::attention::Change::DeliveryBatch {
                    v: 1,
                    batch_id: new_id("batch"),
                    owner: item.person.clone(),
                    audience: "private".into(),
                    binding_id: format!("branch:{}", item.id),
                    cause: cause.into(),
                    eligible_at: Utc::now(),
                    links: vec![link],
                    ambient_count: 0,
                    source_refs: evidence_refs.to_vec(),
                }),
            ));
        }
    }
    evs
}

/// Complete transitive set of runs belonging to `item`'s objective lineage
/// (primary run, woken runs, branch runs, and every descendant sub-agent).
pub(crate) fn objective_lineage_runs(s: &State, item: &Item) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    if !item.run.is_empty() {
        roots.insert(item.run.clone());
    }
    for r in &item.woken_runs {
        if !r.is_empty() {
            roots.insert(r.clone());
        }
    }
    for b in &item.branches {
        if let Some(ref rid) = b.run_id {
            if !rid.is_empty() {
                roots.insert(rid.clone());
            }
        }
    }
    let mut all = roots.clone();
    for rid in &roots {
        for (_, sub) in s.sub_agents.below(rid) {
            all.insert(sub.child);
        }
    }
    all
}

/// Total USD spent across an objective's primary run, woken runs, branches, and
/// sub-agents without double-counting `sub_usd` already rolled into parent runs.
pub(crate) fn objective_lineage_spent_usd(s: &State, item: &Item) -> f64 {
    let all = objective_lineage_runs(s, item);
    let mut total = 0.0f64;
    for rid in &all {
        if let Some(r) = s.runs.get(rid) {
            let has_known_child = s.sub_agents.below(rid).iter().any(|(_, sub)| all.contains(&sub.child));
            total += if has_known_child { r.usd } else { r.spent_usd() };
        }
    }
    total
}

/// Enforce branch-level and objective-level lineage spend caps across `runs`
/// (`runs[0]` and its ancestors) so neither a branch nor any sub-agent below it
/// can outspend its branch budget or parent objective's `max_lineage_usd`.
pub(crate) fn objective_lineage_budget_stop_for_runs(s: &State, runs: &[String]) -> Option<Box<Stop>> {
    let asker = runs.first()?.as_str();
    let run = s.runs.get(asker)?;
    for item in s.open_work.open_of(&run.person) {
        let lineage = objective_lineage_runs(s, item);
        let branch = item.branches.iter().find(|b| b.run_id.as_ref().is_some_and(|brid| runs.iter().any(|r| r == brid)));
        if branch.is_none() && !runs.iter().any(|r| lineage.contains(r)) {
            continue;
        }
        if let Some(b) = branch {
            if let Some(cap) = b.budget_usd {
                let b_spent = b.run_id.as_deref().and_then(|brid| s.runs.get(brid)).map_or_else(|| run.spent_usd(), Run::spent_usd);
                if b_spent >= cap {
                    let why = format!("branch budget used: ${b_spent:.2} of ${cap:.2}");
                    return Some(Box::new(Stop {
                        reason: "budget",
                        notice: format!("Stopped: {why}."),
                        why,
                        details: json!({ "work_id": item.id, "branch_id": b.branch_id, "usd": b_spent, "branch_cap_usd": cap }),
                    }));
                }
            }
        }
        if let Some(cap) = item.max_lineage_usd {
            let total = objective_lineage_spent_usd(s, item);
            if total >= cap {
                let why = format!("objective {} lineage budget used: ${total:.2} of ${cap:.2}", item.id);
                return Some(Box::new(Stop {
                    reason: "budget",
                    notice: format!("Stopped: {why}."),
                    why,
                    details: json!({ "work_id": item.id, "lineage_usd": total, "lineage_cap_usd": cap }),
                }));
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn objective_lineage_budget_stop(s: &State, run: &Run) -> Option<Box<Stop>> {
    let scope = crate::spend::allowance::scope_of_run(s, &run.id);
    objective_lineage_budget_stop_for_runs(s, &scope.runs)
}

/// Clamp remaining pre-call dollar allowance (`Left`) against branch `budget_usd`
/// and objective `max_lineage_usd`, subtracting in-flight `Hold`s across all
/// sibling branches in the objective lineage so concurrent branches cannot overshoot.
pub(crate) fn objective_lineage_left(s: &State, runs: &[String], held: &[crate::spend::holds::Hold], mut left: crate::spend::allowance::Left) -> crate::spend::allowance::Left {
    let Some(asker) = runs.first().and_then(|id| s.runs.get(id)) else {
        return left;
    };
    for item in s.open_work.open_of(&asker.person) {
        let lineage = objective_lineage_runs(s, item);
        let branch = item.branches.iter().find(|b| b.run_id.as_ref().is_some_and(|brid| runs.iter().any(|r| r == brid)));
        if branch.is_none() && !runs.iter().any(|r| lineage.contains(r)) {
            continue;
        }
        if let Some(b) = branch {
            if let (Some(cap), Some(brid)) = (b.budget_usd, b.run_id.as_deref()) {
                let b_spent = s.runs.get(brid).map_or(0.0, Run::spent_usd);
                let b_held: f64 = held.iter().filter(|h| h.runs.iter().any(|r| r == brid)).map(|h| h.usd).sum();
                left = left.under(Some(cap - b_spent - b_held), "branch");
            }
        }
        if let Some(cap) = item.max_lineage_usd {
            let l_spent = objective_lineage_spent_usd(s, item);
            let l_held: f64 = held.iter().filter(|h| h.runs.iter().any(|r| lineage.contains(r))).map(|h| h.usd).sum();
            left = left.under(Some(cap - l_spent - l_held), "objective");
        }
    }
    left
}

impl Kernel {
    /// Bind an originating channel (`slack`, `telegram`, `email`, etc.) to an open
    /// work item and emit an attention wake when an inbound channel message arrives
    /// on that thread.
    pub(crate) async fn bind_channel_to_thread_work(&self, person: &str, channel: &str, thread: &str, task: &str) -> anyhow::Result<()> {
        self.bind_channel_origin_to_work(person, channel, None, None, thread, task).await
    }

    /// Wake or bind open work items originating from a multi-party channel thread
    /// (such as a Slack `@mention` in `(workspace, chat, thread)` or an Email CC thread).
    pub(crate) async fn bind_channel_origin_to_work(
        &self,
        person: &str,
        channel: &str,
        workspace: Option<&str>,
        chat: Option<&str>,
        thread: &str,
        task: &str,
    ) -> anyhow::Result<()> {
        let targets: Vec<(String, bool)> = self.read(|s| {
            s.open_work
                .open_of(person)
                .filter(|i| {
                    i.thread.as_deref() == Some(thread)
                        || i.channel_origin
                            .as_ref()
                            .is_some_and(|o| o.channel == channel && o.thread.as_deref() == Some(thread) && (chat.is_none() || o.chat.is_none() || o.chat.as_deref() == chat))
                })
                .map(|i| (i.id.clone(), i.channel_origin.is_none()))
                .collect()
        });
        if targets.is_empty() {
            return Ok(());
        }
        for (work_id, needs_bind) in targets {
            let wid = work_id.clone();
            let owner = person.to_string();
            let chan = channel.to_string();
            let ws = workspace.map(String::from);
            let ch = chat.map(String::from);
            let thr = thread.to_string();
            let tsk = task.to_string();
            let _ = self
                .try_emit_all::<(), ()>(move |s| {
                    let Some(item) = s.open_work.get(&wid) else {
                        return CheckedPlan::Replay(());
                    };
                    if item.person != owner || !item.status.open() {
                        return CheckedPlan::Replay(());
                    }
                    let mut evs = Vec::new();
                    if needs_bind && item.channel_origin.is_none() {
                        let next_rev = item.revision.saturating_add(1);
                        let cmd_id = format!("bind_channel:{chan}:{thr}");
                        let digest = super::command::digest_command("bind_channel", &json!({ "channel": chan, "thread": thr }));
                        evs.push((
                            "kernel".into(),
                            Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                                v: 1,
                                id: wid.clone(),
                                person: owner.clone(),
                                run: None,
                                command_id: cmd_id,
                                command_digest: digest,
                                expected_revision: item.revision,
                                resulting_revision: next_rev,
                                operation: WorkOp::BindChannel {
                                    origin: ChannelOrigin { channel: chan.clone(), workspace: ws.clone(), chat: ch.clone(), thread: Some(thr.clone()), quiet: false },
                                },
                                what: String::new(),
                                waiting_from: String::new(),
                                note: String::new(),
                                reason: String::new(),
                                blocker_summary: String::new(),
                            }))),
                        ));
                    }
                    let link = crate::attention::DeliveryLink {
                        link_id: new_id("lnk"),
                        source_id: tsk.clone(),
                        source_revision: tsk.clone(),
                        target_id: wid.clone(),
                        wait_generation: 0,
                        target: None,
                    };
                    evs.push((
                        "kernel".into(),
                        Ev::Attention(crate::attention::Change::DeliveryBatch {
                            v: 1,
                            batch_id: new_id("batch"),
                            owner: owner.clone(),
                            audience: "private".into(),
                            binding_id: format!("channel:{chan}:{thr}"),
                            cause: format!("channel_message:{chan}"),
                            eligible_at: Utc::now(),
                            links: vec![link],
                            ambient_count: 0,
                            source_refs: vec![tsk.clone()],
                        }),
                    ));
                    CheckedPlan::Emit(evs, ())
                })
                .await?;
        }
        Ok(())
    }

    /// Bind a concrete principal blocker (e.g. `ask_principal`, `approval`, `secure_form`, or
    /// `takeover_request`) to a continuing work item under `try_emit_all`.
    pub(crate) async fn bind_work_blocker(&self, spec: super::WorkBlockerSpec<'_>) -> anyhow::Result<Option<u64>> {
        let wid = spec.work_id.to_string();
        let owner = spec.person.to_string();
        let rid = spec.run_id.to_string();
        let req_id = spec.request_id.to_string();
        let kind_s = spec.kind.to_string();
        let summary_s = spec.summary.trim().chars().take(super::command::MAX_TEXT_CHARS).collect::<String>();
        let cmd_id = format!("blocker:{}", spec.request_id);
        let operation_id = spec.operation_id;
        let blocks_all_branches = spec.blocks_all_branches;
        let digest =
            super::command::digest_command("set_blocker", &json!({ "request_id": spec.request_id, "operation_id": operation_id, "blocks_all_branches": blocks_all_branches }));
        let out = self
            .try_emit_all::<u64, super::command::CommandConflict>(move |s| {
                let Some(item) = s.open_work.get(&wid) else {
                    return CheckedPlan::Conflict(super::command::CommandConflict::NotFound);
                };
                if item.person != owner || !item.status.open() {
                    return CheckedPlan::Conflict(super::command::CommandConflict::NotFound);
                };
                let next_rev = item.revision.saturating_add(1);
                let matching_branch = item.branches.iter().find(|b| b.run_id.as_deref() == Some(rid.as_str())).map(|b| b.branch_id.clone());
                let operation = if let Some(branch_id) = matching_branch {
                    WorkOp::SetBranchBlocker { branch_id, request_id: Some(req_id.clone()) }
                } else {
                    WorkOp::SetBlocker { request_id: req_id.clone(), operation_id: operation_id.clone(), generation: next_rev, kind: kind_s.clone(), blocks_all_branches }
                };
                let ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                    v: 1,
                    id: wid.clone(),
                    person: owner.clone(),
                    run: Some(rid.clone()),
                    command_id: cmd_id.clone(),
                    command_digest: digest.clone(),
                    expected_revision: item.revision,
                    resulting_revision: next_rev,
                    operation,
                    what: String::new(),
                    waiting_from: String::new(),
                    note: String::new(),
                    reason: String::new(),
                    blocker_summary: summary_s.clone(),
                })));
                CheckedPlan::Emit(vec![("kernel".into(), ev)], next_rev)
            })
            .await?;
        Ok(match out {
            crate::commit::WriteOutcome::Committed { receipt, .. } | crate::commit::WriteOutcome::Replayed(receipt) => Some(receipt),
            crate::commit::WriteOutcome::Conflict(_) => None,
        })
    }

    /// Bind a principal blocker across every open continuing work item matching `run_id`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn bind_work_blockers_for_run(
        &self,
        person: &str,
        run_id: &str,
        request_id: &str,
        operation_id: Option<String>,
        kind: &str,
        summary: &str,
        blocks_all_branches: bool,
    ) {
        let linked_work: Vec<String> = self.read(|s| {
            let Some(r) = s.runs.get(run_id) else {
                return Vec::new();
            };
            let thread = s.tasks.get(&r.task).and_then(|t| t.chat.as_ref()).map(|c| c.thread.clone());
            s.open_work.open_of(person).filter(|w| w.concerns(&r.id, &r.task, thread.as_deref())).map(|w| w.id.clone()).collect()
        });
        for work_id in linked_work {
            let _ = self
                .bind_work_blocker(super::WorkBlockerSpec { person, work_id: &work_id, run_id, request_id, operation_id: operation_id.clone(), kind, summary, blocks_all_branches })
                .await;
        }
    }

    /// Atomically clear any bound principal blocker for `request_id` on `person`'s open work,
    /// and if the blocked run has already terminated (`!run_resumed` and terminal in state),
    /// emit a durable `DeliveryBatch` continuation wake so the objective resumes seamlessly.
    pub(crate) async fn clear_work_blockers_and_wake(&self, person: &str, request_id: &str, run_id: &str, run_resumed: bool, cause: &str) {
        let candidate_ids: Vec<String> = self.read(|s| {
            s.open_work
                .open_of(person)
                .filter(|item| {
                    item.blocker.as_ref().is_some_and(|b| b.request_id == request_id) || item.branches.iter().any(|b| b.blocker_request_id.as_deref() == Some(request_id))
                })
                .map(|i| i.id.clone())
                .collect()
        });
        let mut emitted_wake = false;
        for wid in candidate_ids {
            let owner = person.to_string();
            let req = request_id.to_string();
            let rid = run_id.to_string();
            let cause_s = cause.to_string();
            let res = self
                .try_emit_all::<bool, ()>(move |s| {
                    let Some(item) = s.open_work.get(&wid) else {
                        return CheckedPlan::Replay(false);
                    };
                    if item.person != owner {
                        return CheckedPlan::Replay(false);
                    };
                    let branch_match = item.branches.iter().find(|b| b.blocker_request_id.as_deref() == Some(req.as_str())).cloned();
                    let operation = if let Some(ref b) = branch_match {
                        WorkOp::SetBranchBlocker { branch_id: b.branch_id.clone(), request_id: None }
                    } else if item.blocker.as_ref().is_some_and(|b| b.request_id == req) {
                        WorkOp::ClearBlocker { request_id: req.clone() }
                    } else {
                        return CheckedPlan::Replay(false);
                    };
                    let next_rev = item.revision.saturating_add(1);
                    let cmd_id = format!("clear_blocker:{req}");
                    let digest = super::command::digest_command("clear_blocker", &json!({ "request_id": req }));
                    let mut evs = vec![(
                        "kernel".into(),
                        Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                            v: 1,
                            id: wid.clone(),
                            person: owner.clone(),
                            run: None,
                            command_id: cmd_id,
                            command_digest: digest,
                            expected_revision: item.revision,
                            resulting_revision: next_rev,
                            operation,
                            what: String::new(),
                            waiting_from: String::new(),
                            note: String::new(),
                            reason: String::new(),
                            blocker_summary: String::new(),
                        }))),
                    )];
                    let blocked_run_id = branch_match
                        .as_ref()
                        .and_then(|b| b.run_id.as_deref())
                        .or_else(|| (!rid.is_empty()).then_some(rid.as_str()))
                        .or_else(|| (!item.run.is_empty()).then_some(item.run.as_str()));
                    let run_already_terminal = !run_resumed && blocked_run_id.is_none_or(|r| s.runs.get(r).is_none_or(|st| st.status.terminal()));
                    if item.status.open() && run_already_terminal {
                        let link = crate::attention::DeliveryLink {
                            link_id: new_id("lnk"),
                            source_id: req.clone(),
                            source_revision: format!("{cause_s}:{req}"),
                            target_id: wid.clone(),
                            wait_generation: 0,
                            target: None,
                        };
                        evs.push((
                            "kernel".into(),
                            Ev::Attention(crate::attention::Change::DeliveryBatch {
                                v: 1,
                                batch_id: new_id("batch"),
                                owner: owner.clone(),
                                audience: "private".into(),
                                binding_id: format!("blocker_resolved:{wid}:{req}"),
                                cause: cause_s.clone(),
                                eligible_at: Utc::now(),
                                links: vec![link],
                                ambient_count: 0,
                                source_refs: vec![req.clone()],
                            }),
                        ));
                        return CheckedPlan::Emit(evs, true);
                    }
                    CheckedPlan::Emit(evs, false)
                })
                .await;
            if matches!(res, Ok(crate::commit::WriteOutcome::Committed { receipt: true, .. })) {
                emitted_wake = true;
            }
        }
        if emitted_wake {
            self.due_notify.notify_one();
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_work_blocker_event(s: &State, person: &str, work_id: &str, request_id: &str) -> Option<(String, Ev)> {
        let item = s.open_work.get(work_id)?;
        if item.person != person {
            return None;
        }
        let operation = if let Some(b) = item.branches.iter().find(|b| b.blocker_request_id.as_deref() == Some(request_id)) {
            WorkOp::SetBranchBlocker { branch_id: b.branch_id.clone(), request_id: None }
        } else if item.blocker.as_ref().is_some_and(|b| b.request_id == request_id) {
            WorkOp::ClearBlocker { request_id: request_id.to_string() }
        } else {
            return None;
        };
        let next_rev = item.revision.saturating_add(1);
        let cmd_id = format!("clear_blocker:{request_id}");
        let digest = super::command::digest_command("clear_blocker", &json!({ "request_id": request_id }));
        Some((
            "kernel".into(),
            Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                v: 1,
                id: work_id.to_string(),
                person: person.to_string(),
                run: None,
                command_id: cmd_id,
                command_digest: digest,
                expected_revision: item.revision,
                resulting_revision: next_rev,
                operation,
                what: String::new(),
                waiting_from: String::new(),
                note: String::new(),
                reason: String::new(),
                blocker_summary: String::new(),
            }))),
        ))
    }
}

#[cfg(test)]
#[path = "branches_tests.rs"]
mod tests;
