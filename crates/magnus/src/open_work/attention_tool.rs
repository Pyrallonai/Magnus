//! Model capability `attention` (read, register, amend, cancel).
//!
//! Supports event-only waits (no required `by`), timer-only waits, or
//! alternatives without any mandatory "what to do then" text. Shares the
//! checked writer (`try_emit_all`) and domain projection with `command.rs`.

use super::command::{clean_text, digest_command, CommandConflict};
use super::{Change, CommandApplied, WorkOp};
use crate::boundary::Action;
use crate::commit::WriteOutcome;
use crate::commitments::{due, parse_by_in_zone};
use crate::events::Ev;
use crate::kernel::{CheckedPlan, Kernel};
use chrono::Utc;
use serde_json::{json, Value};

impl Kernel {
    /// Model capability `attention` (read, register, amend, cancel).
    pub(crate) async fn attention_tool(&self, a: &Action, key: &str) -> anyhow::Result<(String, bool, Option<Value>)> {
        let no = |why: String| Ok((format!("Rejected: {why}."), true, None));
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else { anyhow::bail!("no such run") };
        let action = a.input["action"].as_str().map(str::trim).unwrap_or_default();
        match action {
            "read" => {
                let work_id = a.input["work_id"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let waits: Vec<Value> = self.read(|s| {
                    let list = match work_id {
                        Some(wid) => s.attention.active_waits_for_objective(wid),
                        None => s.attention.active_waits_for_owner(&run.person),
                    };
                    list.into_iter()
                        .filter(|w| w.owner == run.person)
                        .map(|w| {
                            json!({
                                "wait_id": w.wait_id,
                                "work_id": w.objective_id,
                                "generation": w.generation,
                                "source_app": w.source_app,
                                "due_at": w.due_at,
                                "expires_at": w.expires_at,
                            })
                        })
                        .collect()
                });
                let data = json!({ "waits": waits });
                Ok((serde_json::to_string_pretty(&data)?, false, Some(data)))
            }
            "register" | "amend" => {
                let work_id = a.input["work_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let explicit_branch_id = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let explicit_wait_id = a.input["wait_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                if action == "amend" && explicit_wait_id.is_none() {
                    return no("wait_id is required for amend".into());
                }
                let on = &a.input["source"];
                let waiting_app = clean_text(&on["app"]).or_else(|| clean_text(&a.input["app"]));
                let waiting_thread = clean_text(&on["thread"]).or_else(|| clean_text(&a.input["thread"]));
                let waiting_from = clean_text(&on["from"]).or_else(|| clean_text(&a.input["from"])).unwrap_or_default();
                let zone = self.read(|s| s.identity.zone(&run.person));
                let by_str = match a.input["by"].as_str().or_else(|| a.input["due_at"].as_str()).filter(|b| !b.trim().is_empty()) {
                    Some(b) => match parse_by_in_zone(b, zone, Utc::now()) {
                        Ok(parsed) => parsed,
                        Err(why) => return no(why),
                    },
                    None => None,
                };
                let due_at = by_str.as_deref().and_then(|b| due(b, zone));
                let has_event = waiting_app.is_some() && (waiting_thread.is_some() || !waiting_from.is_empty());
                if (waiting_thread.is_some() || !waiting_from.is_empty()) && waiting_app.is_none() {
                    return no("source.app is required when waiting on a thread or sender".into());
                }
                if !has_event && due_at.is_none() {
                    return no("register requires an authorized source event (app + thread/from), a due time (by), or both".into());
                }
                let selector = match (&waiting_thread, waiting_from.is_empty()) {
                    (Some(thr), false) => Some(json!({ "thread": thr, "from": waiting_from })),
                    (Some(thr), true) => Some(json!({ "thread": thr })),
                    (None, false) => Some(json!({ "from": waiting_from })),
                    (None, true) => None,
                };
                let wait_id = explicit_wait_id.unwrap_or_else(|| crate::chat::derived("wait", key));
                let objective_id = work_id.clone().unwrap_or_else(|| wait_id.clone());
                let cmd_id = format!("call:{key}");
                let digest = digest_command(
                    action,
                    &json!({
                        "wait_id": wait_id,
                        "work_id": work_id,
                        "branch_id": explicit_branch_id,
                        "app": waiting_app,
                        "thread": waiting_thread,
                        "from": waiting_from,
                        "by": by_str
                    }),
                );
                let person = run.person.clone();
                let run_id = run.id.clone();
                let wait_id_c = wait_id.clone();
                let objective_id_c = objective_id.clone();
                let out = self
                    .try_emit_all::<(u64, u64), CommandConflict>(move |s| {
                        let existing_wait = s.attention.wait(&wait_id_c);
                        if action == "amend" && existing_wait.is_none_or(|w| w.owner != person) {
                            return CheckedPlan::Conflict(CommandConflict::NotFound);
                        }
                        if let Some(ref wid) = work_id {
                            let Some(item) = s.open_work.get(wid) else {
                                return CheckedPlan::Conflict(CommandConflict::NotFound);
                            };
                            if item.person != person {
                                return CheckedPlan::Conflict(CommandConflict::NotFound);
                            }
                        }
                        let next_gen = existing_wait.map_or(1, |w| w.generation.saturating_add(1));
                        let (next_rev, mut evs) = if let Some(ref wid) = work_id {
                            let item = s.open_work.get(wid).cloned();
                            let cur_rev = item.as_ref().map_or(0, |i| i.revision);
                            let mut nr = cur_rev.saturating_add(1);
                            let active_count = s.attention.active_waits_for_objective(wid).iter().filter(|w| w.wait_id != wait_id_c).count() as u32 + 1;
                            let work_ev = Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                                v: 1,
                                id: wid.clone(),
                                person: person.clone(),
                                run: Some(run_id.clone()),
                                command_id: cmd_id.clone(),
                                command_digest: digest.clone(),
                                expected_revision: cur_rev,
                                resulting_revision: nr,
                                operation: WorkOp::SetWaiting {
                                    waiting_app: waiting_app.clone(),
                                    waiting_thread: waiting_thread.clone(),
                                    by: by_str.clone(),
                                    active_waits: active_count,
                                },
                                what: String::new(),
                                waiting_from: waiting_from.clone(),
                                note: String::new(),
                                reason: String::new(),
                                blocker_summary: String::new(),
                            })));
                            let mut work_evs = vec![("kernel".into(), work_ev)];
                            let target_branch = explicit_branch_id.clone().or_else(|| {
                                item.as_ref()
                                    .and_then(|it| it.branches.iter().find(|b| b.status.open() && b.run_id.as_deref() == Some(run_id.as_str())).map(|b| b.branch_id.clone()))
                            });
                            if let Some(bid) = target_branch {
                                if item.as_ref().is_some_and(|it| it.branches.iter().any(|b| b.branch_id == bid && b.status.open())) {
                                    let prev_rev = nr;
                                    nr = nr.saturating_add(1);
                                    work_evs.push((
                                        "kernel".into(),
                                        Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                                            v: 1,
                                            id: wid.clone(),
                                            person: person.clone(),
                                            run: Some(run_id.clone()),
                                            command_id: format!("{cmd_id}:branch_wait"),
                                            command_digest: digest.clone(),
                                            expected_revision: prev_rev,
                                            resulting_revision: nr,
                                            operation: WorkOp::SetBranchWaiting { branch_id: bid, waiting: true },
                                            what: String::new(),
                                            waiting_from: String::new(),
                                            note: String::new(),
                                            reason: String::new(),
                                            blocker_summary: String::new(),
                                        }))),
                                    ));
                                }
                            }
                            (nr, work_evs)
                        } else {
                            let nr = existing_wait.map_or(1, |w| w.objective_revision.saturating_add(1));
                            (nr, Vec::new())
                        };
                        evs.push((
                            "kernel".into(),
                            Ev::Attention(crate::attention::Change::WaitChanged {
                                v: 1,
                                owner: person.clone(),
                                objective_id: objective_id_c.clone(),
                                objective_revision: next_rev,
                                wait_id: wait_id_c.clone(),
                                generation: next_gen,
                                source_app: waiting_app.clone(),
                                selector: selector.clone(),
                                due_at,
                                expires_at: None,
                                active: true,
                            }),
                        ));
                        CheckedPlan::Emit(evs, (next_gen, next_rev))
                    })
                    .await?;
                match out {
                    WriteOutcome::Committed { receipt: (gen, rev), .. } | WriteOutcome::Replayed((gen, rev)) => {
                        let data = json!({ "wait_id": wait_id, "work_id": objective_id, "generation": gen, "revision": rev, "due_at": due_at });
                        Ok((format!("Registered attention wait {wait_id} (generation {gen})."), false, Some(data)))
                    }
                    WriteOutcome::Conflict(CommandConflict::NotFound) => no("referenced work_id or wait_id not found".into()),
                    WriteOutcome::Conflict(c) => no(format!("conflict: {c:?}")),
                }
            }
            "cancel" => {
                let Some(wait_id) = a.input["wait_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from) else {
                    return no("wait_id is required for cancel".into());
                };
                let explicit_branch_id = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let person = run.person.clone();
                let run_id = run.id.clone();
                let cmd_id = format!("call:{key}");
                let digest = digest_command("cancel_wait", &json!({ "wait_id": wait_id, "branch_id": explicit_branch_id }));
                let wait_id_c = wait_id.clone();
                let out = self
                    .try_emit_all::<u64, CommandConflict>(move |s| {
                        let Some(w) = s.attention.wait(&wait_id_c).cloned() else {
                            return CheckedPlan::Conflict(CommandConflict::NotFound);
                        };
                        if w.owner != person {
                            return CheckedPlan::Conflict(CommandConflict::NotFound);
                        }
                        let next_gen = w.generation.saturating_add(1);
                        let mut evs = Vec::new();
                        let next_rev = if let Some(item) = s.open_work.get(&w.objective_id).filter(|i| i.person == person) {
                            let remaining = s.attention.active_waits_for_objective(&w.objective_id).iter().filter(|aw| aw.wait_id != wait_id_c).count() as u32;
                            let mut nr = item.revision.saturating_add(1);
                            evs.push((
                                "kernel".into(),
                                Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                                    v: 1,
                                    id: item.id.clone(),
                                    person: person.clone(),
                                    run: Some(run_id.clone()),
                                    command_id: cmd_id.clone(),
                                    command_digest: digest.clone(),
                                    expected_revision: item.revision,
                                    resulting_revision: nr,
                                    operation: WorkOp::SetWaiting {
                                        waiting_app: if remaining > 0 { item.waiting_app.clone() } else { None },
                                        waiting_thread: if remaining > 0 { item.waiting_thread.clone() } else { None },
                                        by: if remaining > 0 { item.by.clone() } else { None },
                                        active_waits: remaining,
                                    },
                                    what: String::new(),
                                    waiting_from: String::new(),
                                    note: String::new(),
                                    reason: String::new(),
                                    blocker_summary: String::new(),
                                }))),
                            ));
                            let clear_branches: Vec<String> = if let Some(ref bid) = explicit_branch_id {
                                item.branches.iter().filter(|b| b.branch_id == *bid && b.status == super::BranchStatus::Waiting).map(|b| b.branch_id.clone()).collect()
                            } else if remaining == 0 {
                                item.branches.iter().filter(|b| b.status == super::BranchStatus::Waiting).map(|b| b.branch_id.clone()).collect()
                            } else {
                                Vec::new()
                            };
                            for bid in clear_branches {
                                let prev_rev = nr;
                                nr = nr.saturating_add(1);
                                evs.push((
                                    "kernel".into(),
                                    Ev::OpenWork(Change::CommandApplied(Box::new(CommandApplied {
                                        v: 1,
                                        id: item.id.clone(),
                                        person: person.clone(),
                                        run: Some(run_id.clone()),
                                        command_id: format!("{cmd_id}:clear_wait:{bid}"),
                                        command_digest: digest.clone(),
                                        expected_revision: prev_rev,
                                        resulting_revision: nr,
                                        operation: WorkOp::SetBranchWaiting { branch_id: bid, waiting: false },
                                        what: String::new(),
                                        waiting_from: String::new(),
                                        note: String::new(),
                                        reason: String::new(),
                                        blocker_summary: String::new(),
                                    }))),
                                ));
                            }
                            nr
                        } else {
                            w.objective_revision.saturating_add(1)
                        };
                        evs.push((
                            "kernel".into(),
                            Ev::Attention(crate::attention::Change::WaitChanged {
                                v: 1,
                                owner: person.clone(),
                                objective_id: w.objective_id.clone(),
                                objective_revision: next_rev,
                                wait_id: wait_id_c.clone(),
                                generation: next_gen,
                                source_app: None,
                                selector: None,
                                due_at: None,
                                expires_at: None,
                                active: false,
                            }),
                        ));
                        CheckedPlan::Emit(evs, next_gen)
                    })
                    .await?;
                match out {
                    WriteOutcome::Committed { receipt: gen, .. } | WriteOutcome::Replayed(gen) => {
                        Ok((format!("Cancelled attention wait {wait_id} (generation {gen})."), false, Some(json!({ "wait_id": wait_id, "generation": gen, "active": false }))))
                    }
                    WriteOutcome::Conflict(CommandConflict::NotFound) => no(format!("wait {wait_id} not found")),
                    WriteOutcome::Conflict(c) => no(format!("conflict: {c:?}")),
                }
            }
            other => no(format!("unknown attention action '{other}'; use read, register, amend, or cancel")),
        }
    }
}
