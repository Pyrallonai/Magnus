//! Single domain handler for continuing work (`open_work`) and registered
//! attention dependencies (`attention`).
//!
//! Converges authenticated principal HTTP routes (`GET/PATCH/DELETE /v1/open-work`),
//! desktop open-work controls, and model capabilities (`work`, `attention`) onto
//! one checked, revisioned, idempotent writer (`try_emit_all`).

use super::{receipt_json, status_str, Change, CommandApplied, CommandReceipt, Item, Status, WorkOp};
use crate::api::{err, internal};
use crate::boundary::Action;
use crate::commit::WriteOutcome;
use crate::commitments::due;
use crate::events::Ev;
use crate::extract::Caller;
use crate::kernel::{CheckedPlan, Kernel};
use crate::tools::Label;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Maximum words stored in a single `what`, `note`, or `reason` field (in chars).
const MAX_TEXT_CHARS: usize = 300;

/// Maximum evidence references accepted in a single `work` command.
const MAX_EVIDENCE_REFS_PER_CALL: usize = 32;

pub(super) fn clean_text(v: &Value) -> Option<String> {
    let t: String = v.as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
    let t: String = t.chars().take(MAX_TEXT_CHARS).collect();
    (!t.is_empty()).then_some(t)
}

pub(super) fn digest_command(op: &str, payload: &Value) -> String {
    let bytes = serde_json::to_vec(&json!({ "op": op, "payload": payload })).unwrap_or_default();
    hex::encode(&Sha256::digest(&bytes)[..16])
}

pub(crate) struct WorkBlockerSpec<'a> {
    pub person: &'a str,
    pub run_id: &'a str,
    pub work_id: &'a str,
    pub request_id: &'a str,
    pub operation_id: Option<String>,
    pub kind: &'a str,
    pub summary: &'a str,
    pub blocks_all_branches: bool,
}

#[derive(Debug)]
pub(super) enum CommandConflict {
    NotFound,
    StaleRevision { expected: u64, current: u64 },
    CommandMismatch,
    Invalid(String),
}

#[derive(Deserialize)]
struct PatchBody {
    command_id: String,
    expected_revision: u64,
    operation: String,
    #[serde(default)]
    what: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    to_person: Option<String>,
}

#[derive(Deserialize, Default)]
struct DeleteQuery {
    expected_revision: Option<u64>,
    command_id: Option<String>,
}

fn item_view(s: &crate::state::State, i: &Item, w: &super::tool::Words) -> Value {
    let waits: Vec<Value> = s
        .attention
        .active_waits_for_objective(&i.id)
        .into_iter()
        .map(|wr| {
            json!({
                "wait_id": wr.wait_id,
                "generation": wr.generation,
                "source_app": wr.source_app,
                "due_at": wr.due_at,
                "expires_at": wr.expires_at,
            })
        })
        .collect();
    let next_eligible_at = s.attention.active_waits_for_objective(&i.id).into_iter().filter_map(|wr| wr.due_at).min();
    let mut allowed: Vec<&'static str> = Vec::new();
    if i.status.open() {
        allowed.push("amend");
        if i.paused {
            allowed.push("resume");
        } else {
            allowed.push("pause");
        }
        allowed.push("cancel");
        allowed.push("take_over");
        allowed.push("reassign");
    }
    allowed.push("delete");
    let blocker = i.blocker.as_ref().map(|b| {
        let summary = if !w.blocker_summary.is_empty() { w.blocker_summary.clone() } else { b.summary.clone() };
        json!({
            "request_id": b.request_id,
            "operation_id": b.operation_id,
            "generation": b.generation,
            "kind": b.kind,
            "summary": summary,
        })
    });
    json!({
        "id": i.id,
        "revision": i.revision,
        "goal_ref": i.goal_ref,
        "status": status_str(i.status),
        "paused": i.paused,
        "owner_control": i.owner_control,
        "what": w.what,
        "then": w.then,
        "note": w.note,
        "waiting_from": w.waiting_from,
        "waiting_app": i.waiting_app,
        "waiting_thread": i.waiting_thread,
        "by": i.by,
        "thread": i.thread,
        "task": i.task,
        "current_attempt": i.woken_runs.last().cloned().unwrap_or_else(|| i.run.clone()),
        "dependent_operations": waits,
        "branches": super::branches::hydrated_branches(&i.branches, w),
        "channel_origin": i.channel_origin,
        "evidence": i.evidence_refs,
        "next_eligible_at": next_eligible_at,
        "blocker": blocker,
        "allowed_actions": allowed,
        "at": i.at,
        "changed": i.changed,
    })
}

fn cancel_waits_events(s: &crate::state::State, owner: &str, objective_id: &str, next_rev: u64) -> Vec<(String, Ev)> {
    s.attention
        .active_waits_for_objective(objective_id)
        .into_iter()
        .map(|w| {
            (
                "kernel".into(),
                Ev::Attention(crate::attention::Change::WaitChanged {
                    v: 1,
                    owner: owner.into(),
                    objective_id: objective_id.into(),
                    objective_revision: next_rev,
                    wait_id: w.wait_id.clone(),
                    generation: w.generation.saturating_add(1),
                    source_app: None,
                    selector: None,
                    due_at: None,
                    expires_at: None,
                    active: false,
                }),
            )
        })
        .collect()
}

impl Kernel {
    /// The person's open items as the app lists them, soonest due first.
    pub async fn open_work_json(&self, person: &str) -> anyhow::Result<Value> {
        let zone = self.read(|s| s.identity.zone(person));
        let mut open: Vec<Item> = self.read(|s| s.open_work.open_of(person).cloned().collect());
        open.sort_by_key(|i| (i.by.as_deref().and_then(|b| due(b, zone)).is_none(), i.by.as_deref().and_then(|b| due(b, zone))));
        let words = self.open_work_words(person, &open).await?;
        let rows: Vec<Value> = self.read(|s| open.iter().map(|i| item_view(s, i, words.get(&i.id).unwrap_or(&super::tool::Words::default()))).collect());
        Ok(json!({ "open_work": rows }))
    }

    /// Single continuing-work item view for its authenticated owner (`GET /v1/open-work/{id}`).
    pub async fn open_work_one_json(&self, person: &str, id: &str) -> anyhow::Result<Option<Value>> {
        let Some(item) = self.read(|s| s.open_work.get(id).filter(|i| i.person == person).cloned()) else {
            return Ok(None);
        };
        let words = self.open_work_words(person, std::slice::from_ref(&item)).await?;
        let w = words.get(&item.id).cloned().unwrap_or_default();
        Ok(Some(self.read(|s| item_view(s, &item, &w))))
    }

    /// Authenticated principal mutation (`PATCH /v1/open-work/{id}`).
    async fn patch_open_work(&self, person: &str, id: &str, body: PatchBody) -> anyhow::Result<Result<(CommandReceipt, bool), CommandConflict>> {
        let cmd_id = body.command_id.trim().to_string();
        if cmd_id.is_empty() {
            return Ok(Err(CommandConflict::Invalid("command_id is required".into())));
        }
        let op_name = body.operation.trim().to_string();
        let what = body.what.as_deref().and_then(|t| clean_text(&Value::String(t.to_string()))).unwrap_or_default();
        let note = body.note.as_deref().and_then(|t| clean_text(&Value::String(t.to_string()))).unwrap_or_default();
        let reason = body.reason.as_deref().and_then(|t| clean_text(&Value::String(t.to_string()))).unwrap_or_default();
        let to_person = body.to_person.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from);

        let (work_op, cancels_waits) = match op_name.as_str() {
            "amend" => {
                if what.is_empty() && note.is_empty() {
                    return Ok(Err(CommandConflict::Invalid("amend requires what or note".into())));
                }
                (WorkOp::Amend { label: Label::PRINCIPAL }, false)
            }
            "pause" => (WorkOp::Pause, false),
            "resume" => (WorkOp::Resume, false),
            "cancel" => (WorkOp::Cancel, true),
            "take_over" => (WorkOp::TakeOver, true),
            "reassign" => {
                let Some(target) = to_person.clone() else {
                    return Ok(Err(CommandConflict::Invalid("reassign requires to_person".into())));
                };
                if target == person {
                    return Ok(Err(CommandConflict::Invalid("cannot reassign to the current owner".into())));
                }
                if self.person(&target).is_none() || self.read(|s| s.identity.is_turned_off(&target)) {
                    return Ok(Err(CommandConflict::Invalid("target recipient is not an active authorized person".into())));
                }
                (WorkOp::Reassign { to_person: target }, true)
            }
            other => return Ok(Err(CommandConflict::Invalid(format!("unsupported principal operation: {other}")))),
        };

        let digest = digest_command(&op_name, &json!({ "expected_revision": body.expected_revision, "what": what, "note": note, "reason": reason, "to_person": to_person }));
        let id_s = id.to_string();
        let person_s = person.to_string();
        let actor = format!("person:{person}");
        let expected_rev = body.expected_revision;

        let out = self
            .try_emit_all::<CommandReceipt, CommandConflict>(move |s| {
                if let Some(prev) = s.open_work.receipt(&person_s, &id_s, &cmd_id) {
                    if prev.digest == digest {
                        return CheckedPlan::Replay(prev.clone());
                    }
                    return CheckedPlan::Conflict(CommandConflict::CommandMismatch);
                }
                let Some(item) = s.open_work.get(&id_s) else {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                };
                if item.person != person_s {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                }
                if !item.status.open() {
                    return CheckedPlan::Conflict(CommandConflict::Invalid("cannot mutate a closed work item".into()));
                }
                if item.revision != expected_rev {
                    return CheckedPlan::Conflict(CommandConflict::StaleRevision { expected: expected_rev, current: item.revision });
                }
                let next_rev = item.revision.saturating_add(1);
                let resulting_status = match &work_op {
                    WorkOp::Cancel | WorkOp::TakeOver => Status::Done,
                    WorkOp::Reassign { .. } => Status::Active,
                    _ => item.status,
                };
                let ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                    v: 1,
                    id: id_s.clone(),
                    person: person_s.clone(),
                    run: None,
                    command_id: cmd_id.clone(),
                    command_digest: digest.clone(),
                    expected_revision: expected_rev,
                    resulting_revision: next_rev,
                    operation: work_op.clone(),
                    what: what.clone(),
                    waiting_from: String::new(),
                    note: note.clone(),
                    reason: reason.clone(),
                    blocker_summary: String::new(),
                })));
                let mut evs = vec![(actor.clone(), ev)];
                if cancels_waits {
                    evs.extend(cancel_waits_events(s, &person_s, &id_s, next_rev));
                }
                let receipt = CommandReceipt { command_id: cmd_id.clone(), digest: digest.clone(), revision: next_rev, status: resulting_status, outcome: "applied".into() };
                CheckedPlan::Emit(evs, receipt)
            })
            .await?;

        match out {
            WriteOutcome::Committed { receipt, .. } => Ok(Ok((receipt, false))),
            WriteOutcome::Replayed(receipt) => Ok(Ok((receipt, true))),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Test convenience wrapper for deliberate owner removal.
    #[cfg(test)]
    pub(crate) async fn drop_open_work(&self, person: &str, id: &str) -> anyhow::Result<bool> {
        match self.drop_open_work_checked(person, id, None, None).await? {
            Ok(_) => Ok(true),
            Err(CommandConflict::NotFound) => Ok(false),
            Err(_) => Ok(false),
        }
    }

    async fn drop_open_work_checked(&self, person: &str, id: &str, expected_rev: Option<u64>, cmd_id: Option<String>) -> anyhow::Result<Result<bool, CommandConflict>> {
        let id_s = id.to_string();
        let person_s = person.to_string();
        let actor = format!("person:{person}");
        let digest = cmd_id.as_deref().map(|c| digest_command("delete", &json!({ "id": id, "expected_revision": expected_rev, "command_id": c })));
        let out = self
            .try_emit_all::<bool, CommandConflict>(move |s| {
                if let (Some(cid), Some(dig)) = (&cmd_id, &digest) {
                    if let Some(prev) = s.open_work.receipt(&person_s, &id_s, cid) {
                        return if prev.digest == *dig { CheckedPlan::Replay(true) } else { CheckedPlan::Conflict(CommandConflict::CommandMismatch) };
                    }
                }
                let Some(item) = s.open_work.get(&id_s) else {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                };
                if item.person != person_s {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                }
                if let Some(exp) = expected_rev {
                    if item.revision != exp {
                        return CheckedPlan::Conflict(CommandConflict::StaleRevision { expected: exp, current: item.revision });
                    }
                }
                let next_rev = item.revision.saturating_add(1);
                let mut evs = Vec::new();
                if let (Some(cid), Some(dig)) = (&cmd_id, &digest) {
                    evs.push((
                        actor.clone(),
                        Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                            v: 1,
                            id: id_s.clone(),
                            person: person_s.clone(),
                            run: None,
                            command_id: cid.clone(),
                            command_digest: dig.clone(),
                            expected_revision: item.revision,
                            resulting_revision: next_rev,
                            operation: WorkOp::Cancel,
                            what: String::new(),
                            waiting_from: String::new(),
                            note: String::new(),
                            reason: "deleted".into(),
                            blocker_summary: String::new(),
                        }))),
                    ));
                }
                evs.push((actor.clone(), Ev::OpenWork(Change::Dropped { id: id_s.clone(), person: person_s.clone() })));
                evs.extend(cancel_waits_events(s, &person_s, &id_s, next_rev));
                CheckedPlan::Emit(evs, true)
            })
            .await?;

        match out {
            WriteOutcome::Committed { .. } => {
                self.close_plans_of(id).await;
                Ok(Ok(true))
            }
            WriteOutcome::Replayed(_) => Ok(Ok(true)),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Model capability `work` (read, create, amend, link_evidence, resolve).
    /// Rejects owner-only controls (`pause`, `resume`, `cancel`, `take_over`,
    /// `reassign`, `delete`, `handed_back`, `needs_you`, writable `owner`) and
    /// never infers an unspecified target id from thread context.
    pub(crate) async fn work_tool(self: &Arc<Self>, a: &Action, key: &str) -> anyhow::Result<(String, bool, Option<Value>)> {
        let no = |why: String| Ok((format!("Rejected: {why}."), true, None));
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else { anyhow::bail!("no such run") };
        let action = a.input["action"].as_str().map(str::trim).unwrap_or_default();
        if a.input.get("owner").is_some() || a.input.get("person").is_some() || a.input.get("to_person").is_some() || a.input.get("status").is_some() {
            return no("owner, status, and transfer fields are not writable by the model".into());
        }
        match action {
            "read" => {
                if let Some(id) = a.input["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let Some(view) = self.open_work_one_json(&run.person, id).await? else {
                        return no(format!("work item {id} not found"));
                    };
                    return Ok((serde_json::to_string_pretty(&view)?, false, Some(view)));
                }
                let list = self.open_work_json(&run.person).await?;
                Ok((serde_json::to_string_pretty(&list)?, false, Some(list)))
            }
            "create" => {
                let Some(what) = clean_text(&a.input["what"]) else {
                    return no("what is required to create continuing work".into());
                };
                let goal_ref = clean_text(&a.input["goal_ref"]);
                let max_lineage_usd = a.input["max_lineage_usd"].as_f64().filter(|v| v.is_finite() && *v > 0.0);
                let (thread, channel_origin) = self.read(|s| {
                    let thr = s.tasks.get(&run.task).and_then(|t| t.chat.as_ref().map(|c| c.thread.clone()));
                    let origin = thr.as_deref().and_then(|t| {
                        s.channels.channel_of_thread(t).map(|ch| super::ChannelOrigin {
                            channel: ch.to_string(),
                            workspace: None,
                            chat: None,
                            thread: Some(t.to_string()),
                            quiet: false,
                        })
                    });
                    (thr, origin)
                });
                let id = crate::chat::derived("work", key);
                let cmd_id = format!("call:{key}");
                let digest = digest_command("create", &json!({ "what": what, "goal_ref": goal_ref, "max_lineage_usd": max_lineage_usd }));
                let id_c = id.clone();
                let person = run.person.clone();
                let run_id = run.id.clone();
                let task_id = run.task.clone();
                let label = Label { untrusted: run.untrusted, private: run.private };
                let out = self
                    .try_emit_all::<CommandReceipt, CommandConflict>(move |s| {
                        if let Some(prev) = s.open_work.receipt(&person, &id_c, &cmd_id) {
                            return if prev.digest == digest { CheckedPlan::Replay(prev.clone()) } else { CheckedPlan::Conflict(CommandConflict::CommandMismatch) };
                        }
                        let ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                            v: 1,
                            id: id_c.clone(),
                            person: person.clone(),
                            run: Some(run_id.clone()),
                            command_id: cmd_id.clone(),
                            command_digest: digest.clone(),
                            expected_revision: 0,
                            resulting_revision: 1,
                            operation: WorkOp::Create {
                                goal_ref: goal_ref.clone(),
                                task: Some(task_id.clone()),
                                thread: thread.clone(),
                                label,
                                max_lineage_usd,
                                channel_origin: channel_origin.clone(),
                            },
                            what: what.clone(),
                            waiting_from: String::new(),
                            note: String::new(),
                            reason: String::new(),
                            blocker_summary: String::new(),
                        })));
                        let receipt = CommandReceipt { command_id: cmd_id.clone(), digest: digest.clone(), revision: 1, status: Status::Active, outcome: "applied".into() };
                        CheckedPlan::Emit(vec![("kernel".into(), ev)], receipt)
                    })
                    .await?;
                match out {
                    WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => {
                        Ok((format!("Created work item {id} (revision {}).", receipt.revision), false, Some(receipt_json(&id, &receipt))))
                    }
                    WriteOutcome::Conflict(c) => no(format!("conflict: {c:?}")),
                }
            }
            "amend" | "link_evidence" | "resolve" | "spawn_branch" | "complete_branch" | "fail_branch" => {
                // Explicit target id is mandatory: never infer from thread context.
                let Some(id) = a.input["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from) else {
                    return no("explicit target id is required for mutating existing work".into());
                };
                let expected_rev = a.input["expected_revision"].as_u64();
                let mut what = clean_text(&a.input["what"]).unwrap_or_default();
                let note = clean_text(&a.input["note"]).unwrap_or_default();
                let reason = clean_text(&a.input["reason"]).unwrap_or_default();
                let evidence_refs: Vec<String> = a.input["evidence_refs"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)).take(MAX_EVIDENCE_REFS_PER_CALL).collect())
                    .unwrap_or_default();
                let mut branch_id_for_digest: Option<String> = None;
                let mut budget_for_digest: Option<f64> = None;
                let mut spawned_child: Option<(String, String)> = None;
                let work_op = match action {
                    "amend" => {
                        if what.is_empty() && note.is_empty() {
                            return no("amend requires what or note".into());
                        }
                        WorkOp::Amend { label: Label { untrusted: run.untrusted, private: run.private } }
                    }
                    "link_evidence" => {
                        if evidence_refs.is_empty() {
                            return no("link_evidence requires at least one evidence_refs entry".into());
                        }
                        WorkOp::LinkEvidence { evidence_refs: evidence_refs.clone() }
                    }
                    "resolve" => WorkOp::Resolve { evidence_refs: evidence_refs.clone() },
                    "spawn_branch" => {
                        let branch_id = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(|| crate::kernel::new_id("br"));
                        let label = clean_text(&a.input["label"]).or_else(|| (!what.is_empty()).then(|| what.clone())).unwrap_or_else(|| branch_id.clone());
                        what = label;
                        let budget_usd = a.input["budget_usd"].as_f64().filter(|v| v.is_finite() && *v > 0.0);
                        branch_id_for_digest = Some(branch_id.clone());
                        budget_for_digest = budget_usd;
                        let (task_id, run_id) = if let Some(prompt) = clean_text(&a.input["prompt"]) {
                            // Verify target item exists and is open before spawning a background child run.
                            let can_spawn =
                                self.read(|s| s.open_work.get(&id).is_some_and(|i| i.person == run.person && i.status.open() && expected_rev.is_none_or(|e| i.revision == e)));
                            if !can_spawn {
                                return no(format!("work item {id} is not open or revision does not match"));
                            }
                            let child_action = Action {
                                run: a.run.clone(),
                                call_id: format!("{}:branch:{branch_id}", a.call_id),
                                step_id: a.step_id.clone(),
                                tool: "start_sub_agent".into(),
                                input: json!({
                                    "goal": prompt,
                                    "background": true,
                                    "tools": a.input.get("tools").cloned().unwrap_or(Value::Null),
                                }),
                                issuer: a.issuer,
                            };
                            let (msg, is_err, meta) = self.start_sub_agent(&child_action).await?;
                            if is_err {
                                return no(msg);
                            }
                            let ct = meta.as_ref().and_then(|m| m["task"].as_str()).map(String::from);
                            let cr = meta.as_ref().and_then(|m| m["child_run"].as_str()).map(String::from);
                            if let (Some(t), Some(r)) = (ct.clone(), cr.clone()) {
                                spawned_child = Some((t, r));
                            }
                            (ct, cr)
                        } else {
                            let explicit_task = a.input["task_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                            let explicit_run = a.input["run_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                            (explicit_task, explicit_run)
                        };
                        WorkOp::SpawnBranch { branch_id, task_id, run_id, budget_usd }
                    }
                    "complete_branch" => {
                        let Some(branch_id) = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from) else {
                            return no("complete_branch requires branch_id".into());
                        };
                        branch_id_for_digest = Some(branch_id.clone());
                        WorkOp::CompleteBranch { branch_id, evidence_refs: evidence_refs.clone() }
                    }
                    "fail_branch" => {
                        let Some(branch_id) = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from) else {
                            return no("fail_branch requires branch_id".into());
                        };
                        branch_id_for_digest = Some(branch_id.clone());
                        WorkOp::FailBranch { branch_id }
                    }
                    _ => unreachable!(),
                };
                let cmd_id = format!("call:{key}");
                let digest = digest_command(
                    action,
                    &json!({
                        "id": id,
                        "expected_revision": expected_rev,
                        "what": what,
                        "note": note,
                        "reason": reason,
                        "evidence_refs": evidence_refs,
                        "branch_id": branch_id_for_digest,
                        "budget_usd": budget_for_digest,
                    }),
                );
                let id_c = id.clone();
                let person = run.person.clone();
                let run_id = run.id.clone();
                let cancels_waits = action == "resolve";
                let out = self
                    .try_emit_all::<CommandReceipt, CommandConflict>(move |s| {
                        if let Some(prev) = s.open_work.receipt(&person, &id_c, &cmd_id) {
                            return if prev.digest == digest { CheckedPlan::Replay(prev.clone()) } else { CheckedPlan::Conflict(CommandConflict::CommandMismatch) };
                        }
                        let Some(item) = s.open_work.get(&id_c) else {
                            return CheckedPlan::Conflict(CommandConflict::NotFound);
                        };
                        if item.person != person {
                            return CheckedPlan::Conflict(CommandConflict::NotFound);
                        }
                        if !item.status.open() {
                            return CheckedPlan::Conflict(CommandConflict::Invalid("cannot mutate a closed work item".into()));
                        }
                        if let Some(exp) = expected_rev {
                            if item.revision != exp {
                                return CheckedPlan::Conflict(CommandConflict::StaleRevision { expected: exp, current: item.revision });
                            }
                        }
                        let next_rev = item.revision.saturating_add(1);
                        let resulting_status = if action == "resolve" { Status::Done } else { item.status };
                        let ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                            v: 1,
                            id: id_c.clone(),
                            person: person.clone(),
                            run: Some(run_id.clone()),
                            command_id: cmd_id.clone(),
                            command_digest: digest.clone(),
                            expected_revision: item.revision,
                            resulting_revision: next_rev,
                            operation: work_op.clone(),
                            what: what.clone(),
                            waiting_from: String::new(),
                            note: note.clone(),
                            reason: reason.clone(),
                            blocker_summary: String::new(),
                        })));
                        let mut evs = vec![("kernel".into(), ev)];
                        if cancels_waits {
                            evs.extend(cancel_waits_events(s, &person, &id_c, next_rev));
                        }
                        let receipt =
                            CommandReceipt { command_id: cmd_id.clone(), digest: digest.clone(), revision: next_rev, status: resulting_status, outcome: "applied".into() };
                        CheckedPlan::Emit(evs, receipt)
                    })
                    .await?;
                match out {
                    WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => {
                        let mut data = receipt_json(&id, &receipt);
                        if let Some((ct, cr)) = spawned_child {
                            if let Some(obj) = data.as_object_mut() {
                                obj.insert("branch_task_id".into(), json!(ct));
                                obj.insert("branch_run_id".into(), json!(cr));
                            }
                        }
                        Ok((format!("Updated work item {id} (revision {}, status {}).", receipt.revision, status_str(receipt.status)), false, Some(data)))
                    }
                    WriteOutcome::Conflict(CommandConflict::NotFound) => no(format!("work item {id} not found")),
                    WriteOutcome::Conflict(CommandConflict::StaleRevision { expected, current }) => no(format!("stale revision for {id}: expected {expected}, current {current}")),
                    WriteOutcome::Conflict(c) => no(format!("conflict: {c:?}")),
                }
            }
            "pause" | "resume" | "cancel" | "take_over" | "reassign" | "delete" | "drop" | "hand_back" | "handed_back" | "needs_you" => {
                no(format!("operation '{action}' is owner-only and cannot be invoked by the model"))
            }
            other => no(format!("unknown work action '{other}'; use read, create, amend, link_evidence, resolve, spawn_branch, complete_branch, or fail_branch")),
        }
    }

    /// Bind a concrete principal blocker (e.g. `ask_principal` or `takeover_request`)
    /// to a continuing work item. If `spec.run_id` belongs to a branch, blocks only
    /// that branch via `WorkOp::SetBranchBlocker` so sibling branches stay active;
    /// otherwise sets an item-level blocker.
    pub(crate) async fn bind_work_blocker(&self, spec: WorkBlockerSpec<'_>) -> anyhow::Result<Option<u64>> {
        let wid = spec.work_id.to_string();
        let owner = spec.person.to_string();
        let rid = spec.run_id.to_string();
        let req_id = spec.request_id.to_string();
        let kind_s = spec.kind.to_string();
        let summary_s = clean_text(&Value::String(spec.summary.to_string())).unwrap_or_default();
        let cmd_id = format!("blocker:{}", spec.request_id);
        let operation_id = spec.operation_id;
        let blocks_all_branches = spec.blocks_all_branches;
        let digest = digest_command("set_blocker", &json!({ "request_id": spec.request_id, "operation_id": operation_id, "blocks_all_branches": blocks_all_branches }));
        let out = self
            .try_emit_all::<u64, CommandConflict>(move |s| {
                let Some(item) = s.open_work.get(&wid) else {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                };
                if item.person != owner || !item.status.open() {
                    return CheckedPlan::Conflict(CommandConflict::NotFound);
                }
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
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Some(receipt),
            WriteOutcome::Conflict(_) => None,
        })
    }

    /// Clear a bound principal blocker (item-level or branch-level) when its `request_id` is resolved.
    pub(crate) fn clear_work_blocker_event(s: &crate::state::State, person: &str, work_id: &str, request_id: &str) -> Option<(String, Ev)> {
        let item = s.open_work.get(work_id)?;
        if item.person != person {
            return None;
        }
        let branch_match = item.branches.iter().find(|b| b.blocker_request_id.as_deref() == Some(request_id)).map(|b| b.branch_id.clone());
        let operation = if let Some(branch_id) = branch_match {
            WorkOp::SetBranchBlocker { branch_id, request_id: None }
        } else if item.blocker.as_ref().is_some_and(|b| b.request_id == request_id) {
            WorkOp::ClearBlocker { request_id: request_id.into() }
        } else {
            return None;
        };
        let next_rev = item.revision.saturating_add(1);
        let cmd_id = format!("clear_blocker:{request_id}");
        let digest = digest_command("clear_blocker", &json!({ "request_id": request_id }));
        Some((
            "kernel".into(),
            Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                v: 1,
                id: work_id.into(),
                person: person.into(),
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

pub fn router() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/open-work", get(list)).route("/v1/open-work/{id}", get(get_one).patch(patch_one).delete(drop_one))
}

async fn list(State(k): State<Arc<Kernel>>, Caller(p): Caller) -> Response {
    match k.open_work_json(&p.id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

async fn get_one(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>) -> Response {
    match k.open_work_one_json(&p.id, &id).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such open work"),
        Err(e) => internal(e),
    }
}

async fn patch_one(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>, Json(body): Json<PatchBody>) -> Response {
    match k.patch_open_work(&p.id, &id, body).await {
        Ok(Ok((receipt, replayed))) => Json(json!({ "receipt": receipt_json(&id, &receipt), "replayed": replayed })).into_response(),
        Ok(Err(CommandConflict::NotFound)) => err(StatusCode::NOT_FOUND, "no such open work"),
        Ok(Err(CommandConflict::StaleRevision { expected, current })) => err(StatusCode::CONFLICT, format!("stale revision: expected {expected}, current {current}")),
        Ok(Err(CommandConflict::CommandMismatch)) => err(StatusCode::CONFLICT, "command_id reused with different payload"),
        Ok(Err(CommandConflict::Invalid(why))) => err(StatusCode::BAD_REQUEST, why),
        Err(e) => internal(e),
    }
}

async fn drop_one(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>, Query(q): Query<DeleteQuery>) -> Response {
    match k.drop_open_work_checked(&p.id, &id, q.expected_revision, q.command_id).await {
        Ok(Ok(_)) => Json(json!({ "dropped": id })).into_response(),
        Ok(Err(CommandConflict::NotFound)) => err(StatusCode::NOT_FOUND, "no such open work"),
        Ok(Err(CommandConflict::StaleRevision { expected, current })) => err(StatusCode::CONFLICT, format!("stale revision: expected {expected}, current {current}")),
        Ok(Err(CommandConflict::CommandMismatch)) => err(StatusCode::CONFLICT, "command_id reused with different payload"),
        Ok(Err(CommandConflict::Invalid(why))) => err(StatusCode::BAD_REQUEST, why),
        Err(e) => internal(e),
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
