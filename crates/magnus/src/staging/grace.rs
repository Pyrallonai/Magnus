//! Delayed dispatch with one-click undo grace window for standing mandates (Phase 2B).
//!
//! When a person's live standing allow rule sets `grace_window_secs > 0` and covers
//! a stageable action, the kernel atomically stages the action with a bounded
//! `EffectReservation` (`unconditional: true`, `dispatch_at: Some(now + grace_window_secs)`,
//! `mandate_rule_id: Some(rule_id)`), posts a quiet notice, and returns non-blocking
//! status `"scheduled_with_grace"` so the run continues uninterrupted.
//!
//! Before `dispatch_at`, the owner can cancel or trigger immediate dispatch via
//! `POST /v1/staged/{id}/grace` (`command_id` + `expected_revision` idempotent).
//! Once `dispatch_at` elapses, `Kernel::dispatch_grace_due` rechecks the live
//! standing rule and dispatches through the single fenced `send_staged_authorized` path.

use super::condition_routes::is_dispatch_unresolved;
use super::send::{Claim, Sent};
use super::{Change, DestinationProvenance, Resolution, StageKind, StagedAuth, StagedItem};
use crate::boundary::{Action, DispatchBinding, Facts, Shown};
use crate::commit::WriteOutcome;
use crate::events::Ev;
use crate::kernel::{new_id, CheckedPlan, Kernel};
use crate::state::{Run, State};
use anyhow::Result;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Operations accepted by `POST /v1/staged/{id}/grace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraceOp {
    Cancel,
    SendNow,
    Edit,
}

/// Request body for `POST /v1/staged/{id}/grace`.
#[derive(Clone, Debug, Deserialize)]
pub struct GraceCommandBody {
    pub command_id: String,
    pub expected_revision: u64,
    pub operation: GraceOp,
    #[serde(default)]
    pub edited_input: Option<Value>,
}

fn grace_command_digest(staged_id: &str, expected_revision: u64, op: GraceOp, edited_input: Option<&Value>) -> String {
    let op_str = match op {
        GraceOp::Cancel => "cancel",
        GraceOp::SendNow => "send_now",
        GraceOp::Edit => "edit",
    };
    let edit_str = edited_input.map(|v| v.to_string()).unwrap_or_default();
    let raw = format!("grace_v1|{staged_id}|{expected_revision}|{op_str}|{edit_str}");
    format!("gcmd_{}", &hex::encode(Sha256::digest(raw.as_bytes()))[..24])
}

/// Safe grace-window projection surfaced on `GET /v1/staged` when an item is
/// pending delayed dispatch under a standing mandate.
pub(crate) fn grace_view(s: &State, item: &StagedItem) -> Option<Value> {
    let resv = item.reservation.as_ref()?;
    let dispatch_at = resv.dispatch_at?;
    if !resv.unconditional || resv.cancelled {
        return None;
    }
    let unresolved = is_dispatch_unresolved(s, item);
    let state_str = if unresolved {
        "dispatch_unresolved"
    } else if resv.consumed {
        "dispatching"
    } else {
        "pending_grace"
    };
    let allowed: Vec<&'static str> = if unresolved { vec!["cancel"] } else { vec!["cancel", "send_now", "edit"] };
    Some(json!({
        "revision": item.revision,
        "state": state_str,
        "dispatch_at": dispatch_at,
        "mandate_rule_id": resv.mandate_rule_id,
        "dispatch_unresolved": unresolved,
        "allowed_actions": allowed,
    }))
}

impl super::Ledger {
    /// Unresolved grace-window reservations whose `dispatch_at` has elapsed.
    pub(crate) fn grace_due(&self, now: DateTime<Utc>) -> Vec<StagedItem> {
        self.items
            .values()
            .filter(|i| {
                i.resolution.is_none() && i.reservation.as_ref().is_some_and(|r| !r.consumed && !r.cancelled && r.unconditional && r.dispatch_at.is_some_and(|at| at <= now))
            })
            .cloned()
            .collect()
    }

    /// Earliest upcoming `dispatch_at` across pending unconsumed grace-window reservations.
    pub(crate) fn next_grace_due(&self) -> Option<DateTime<Utc>> {
        self.items
            .values()
            .filter(|i| i.resolution.is_none())
            .filter_map(|i| {
                let r = i.reservation.as_ref()?;
                (!r.consumed && !r.cancelled && r.unconditional).then_some(r.dispatch_at).flatten()
            })
            .min()
    }
}

pub(crate) enum GraceCommandResult {
    Ok(Value),
    Conflict(Value),
}

impl Kernel {
    /// Re-verify that the standing mandate rule still covers `item` at `now`
    /// (including edited recipients/tool/effect, blast-radius tier, financial cap,
    /// and absence of any overriding Block rule).
    async fn grace_mandate_still_covers(&self, item: &StagedItem, rule_id: &str, now: DateTime<Utc>) -> bool {
        let Some(rule) = self.rules_for(&item.person).into_iter().find(|r| r.id == rule_id) else {
            return false;
        };
        let Some(f) = crate::boundary::facts(self, &item.tool) else {
            return false;
        };
        let Some(person) = self.person(&item.person) else {
            return false;
        };
        let Some(run) = self.read(|s| s.runs.get(&item.run).cloned()) else {
            return rule.live_at(now) && rule.effect() == crate::rules::Effect::Allow;
        };
        let a = Action {
            run: item.run.clone(),
            call_id: item.id.clone(),
            step_id: item.id.clone(),
            tool: item.tool.clone(),
            input: item.input.clone(),
            issuer: crate::boundary::Issuer::Model,
        };
        let shown = self.read_destinations(&a, &f, &run, &person).await.ok().flatten();
        let dests = self.destinations_of(&a, &f, shown.as_ref());
        let tainted_new_dest = if run.untrusted && run.private && !dests.is_empty() {
            let typed: Vec<crate::envelope::Destination> = dests.iter().filter_map(|d| crate::envelope::Destination::parse_for_app(&f.app, d)).collect();
            if typed.is_empty() {
                true
            } else if let Ok(env) = self.ensure_envelope(&run).await {
                !env.allows_all(&typed)
            } else {
                true
            }
        } else {
            false
        };
        self.rule_covers_action_at(&rule, &a, &run, &f, shown.as_ref(), tainted_new_dest, now, Some(&item.id))
    }

    /// Atomically stage a mandate-covered stageable action with an undo grace window,
    /// emit its bounded `EffectReservation`, and emit a quiet notice.
    /// `Ev::Rule(Change::Used)` is deferred until dispatch succeeds so a `once: true`
    /// rule remains live at `dispatch_at` and is not consumed if cancelled.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stage_grace_action(
        &self,
        a: &Action,
        run: &Run,
        f: &Facts,
        shown: Option<&Shown>,
        kind: StageKind,
        dests: &[String],
        rule_id: &str,
        grace_secs: u64,
    ) -> Result<(String, DateTime<Utc>)> {
        let now = Utc::now();
        let dispatch_at = now + Duration::seconds(grace_secs as i64);
        let id = new_id("staged");
        let reservation_id = new_id("resv");
        let operation_id = new_id("op");
        let by = format!("person:{}", run.person);
        let title = f.connector.as_ref().and_then(|c| c.title.clone());
        let account = f.connector.as_ref().and_then(|c| self.resolve_account(run, c, Some(&a.input)).ok()).and_then(|acc| self.slot_account_label(&f.app, &acc));
        let sentence = crate::asks::sentence(&a.tool, &f.app, title.as_deref(), f.risk.as_str(), dests);
        let provenance = dests.iter().map(|d| DestinationProvenance { destination: d.clone(), source: format!("Covered by standing rule {rule_id}") }).collect();
        let item = StagedItem {
            id: id.clone(),
            run: a.run.clone(),
            task: run.task.clone(),
            person: run.person.clone(),
            tool: a.tool.clone(),
            app: f.app.clone(),
            app_title: title,
            account,
            kind,
            sentence: sentence.clone(),
            input: a.input.clone(),
            shown: shown.map(Shown::details),
            provenance,
            created_at: now,
            resolution: None,
            grant_id: Some(rule_id.to_string()),
            hash: Some(crate::boundary::shown_hash(a, shown)),
            plan: None,
            revision: 0,
            condition: None,
            condition_deadline: None,
            reservation: None,
            dispatch_attempt: None,
            commands: Default::default(),
        };
        let notice_details = json!({
            "reason": "grace_window",
            "staged_id": id,
            "dispatch_at": dispatch_at,
            "grace_window_secs": grace_secs,
            "mandate_rule_id": rule_id,
        });
        let notice = self.notice_to(Some(run.task.clone()), Some(a.run.clone()), run.person.clone(), format!("Scheduled ({grace_secs}s undo window): {sentence}"), notice_details);
        self.emit_all(vec![
            ("kernel", Ev::Staged(Change::Created(Box::new(item)))),
            (
                "kernel",
                Ev::Staged(Change::EffectReserved {
                    id: id.clone(),
                    reservation_id,
                    operation_id,
                    generation: 1,
                    approval_revision: 1,
                    by,
                    reserved_at: now,
                    unconditional: true,
                    dispatch_at: Some(dispatch_at),
                    mandate_rule_id: Some(rule_id.to_string()),
                }),
            ),
            ("kernel", notice),
        ])
        .await?;
        self.due_notify.notify_one();
        Ok((id, dispatch_at))
    }

    /// Sweep and dispatch grace-window reservations whose `dispatch_at` has elapsed.
    /// Re-verifies full standing mandate coverage; narrowed, revoked, or expired mandates
    /// cancel the reservation without dispatching, while temporary kill-switch/app holds
    /// leave the reservation pending until lifted.
    pub(crate) async fn dispatch_grace_due(self: &Arc<Self>, now: DateTime<Utc>) {
        if self.read(|s| s.vault.kill_switch()) {
            return;
        }
        let due = self.read(|s| s.staged.grace_due(now));
        for item in due {
            let Some(_claim) = Claim::take(&item.id) else { continue };
            let app_opt = (!item.app.is_empty()).then_some(item.app.as_str());
            if self.hold(&crate::halts::Subject::person_app(&item.person, app_opt), crate::halts::Phase::Call).is_some() {
                continue;
            }
            let snapshot = self.read(|s| {
                let cur = s.staged.get(&item.id)?.clone();
                if cur.resolution.is_some() {
                    return None;
                }
                let resv = cur.reservation.clone()?;
                if resv.consumed || resv.cancelled || !resv.unconditional || resv.dispatch_at.is_none_or(|at| at > now) {
                    return None;
                }
                Some((cur, resv))
            });
            let Some((fresh_item, resv)) = snapshot else { continue };
            let id = fresh_item.id.clone();
            let mandate_ok = match resv.mandate_rule_id.as_deref() {
                Some(rid) => self.grace_mandate_still_covers(&fresh_item, rid, now).await,
                None => true,
            };
            if !mandate_ok {
                let _ = self
                    .emit_all(vec![
                        (
                            "kernel",
                            Ev::Staged(Change::ReservationCancelled {
                                id: id.clone(),
                                reservation_id: resv.reservation_id.clone(),
                                reason: "mandate_narrowed_or_revoked".into(),
                                at: now,
                            }),
                        ),
                        ("kernel", Ev::Staged(Change::Resolved { id, outcome: Resolution::Discarded, by: "kernel".into(), grant_id: None })),
                    ])
                    .await;
                continue;
            }
            let binding = DispatchBinding {
                staged_id: id.clone(),
                reservation_id: resv.reservation_id.clone(),
                operation_id: resv.operation_id.clone(),
                generation: resv.generation,
                account_slot: None,
                connection_generation: None,
            };
            match Box::pin(self.send_staged_authorized(&fresh_item, &resv.by, StagedAuth::ScopedReservation(binding))).await {
                Ok(Sent::Done) => {
                    let mut evs = vec![(
                        "kernel",
                        Ev::Staged(Change::Resolved { id: id.clone(), outcome: Resolution::Sent, by: "kernel:grace".into(), grant_id: fresh_item.grant_id.clone() }),
                    )];
                    if let Some(rid) = resv.mandate_rule_id.clone() {
                        evs.push(("kernel", Ev::Rule(crate::rules::Change::Used { id: rid, run: fresh_item.run.clone(), call_id: id })));
                    }
                    let _ = self.emit_all(evs).await;
                }
                Ok(Sent::Changed(_)) => {
                    let _ = self.emit("kernel", Ev::Staged(Change::Resolved { id, outcome: Resolution::Edited, by: "kernel".into(), grant_id: None })).await;
                }
                Ok(Sent::NotDone(why)) => {
                    tracing::warn!("grace dispatch {id} did not go: {why}");
                    let unresolved = self.read(|s| s.staged.get(&id).is_some_and(|cur| is_dispatch_unresolved(s, cur)));
                    if !unresolved {
                        let _ = self
                            .emit_all(vec![
                                (
                                    "kernel",
                                    Ev::Staged(Change::ReservationCancelled {
                                        id: id.clone(),
                                        reservation_id: resv.reservation_id.clone(),
                                        reason: format!("dispatch_failed: {why}"),
                                        at: now,
                                    }),
                                ),
                                ("kernel", Ev::Staged(Change::Resolved { id, outcome: Resolution::Discarded, by: "kernel".into(), grant_id: None })),
                            ])
                            .await;
                    }
                }
                Err(e) => {
                    tracing::warn!("grace dispatch {id} failed: {e:#}");
                    let unresolved = self.read(|s| s.staged.get(&id).is_some_and(|cur| is_dispatch_unresolved(s, cur)));
                    if !unresolved {
                        let _ = self
                            .emit_all(vec![
                                (
                                    "kernel",
                                    Ev::Staged(Change::ReservationCancelled {
                                        id: id.clone(),
                                        reservation_id: resv.reservation_id.clone(),
                                        reason: format!("dispatch_error: {e:#}"),
                                        at: now,
                                    }),
                                ),
                                ("kernel", Ev::Staged(Change::Resolved { id, outcome: Resolution::Discarded, by: "kernel".into(), grant_id: None })),
                            ])
                            .await;
                    }
                }
            }
        }
    }

    /// Handle an authenticated `POST /v1/staged/{id}/grace` command (`cancel` | `send_now` | `edit`).
    pub(crate) async fn handle_grace_command(self: &Arc<Self>, id: &str, person_id: &str, body: GraceCommandBody) -> Result<GraceCommandResult> {
        let cmd_id = body.command_id.trim();
        if cmd_id.is_empty() {
            return Ok(GraceCommandResult::Conflict(json!({ "error": "command_id is required" })));
        }
        let Some(_claim) = Claim::take(id) else {
            return Ok(GraceCommandResult::Conflict(json!({ "error": "staged item is currently busy" })));
        };
        let req_digest = grace_command_digest(id, body.expected_revision, body.operation, body.edited_input.as_ref());
        let by = format!("person:{person_id}");
        let now = Utc::now();

        // For `GraceOp::Edit` on a provider-held `NativeDraft`, update the remote draft
        // and re-read its destinations/hash outside the writer lock before committing.
        let mut prepared_native_edit: Option<(StagedItem, Value, Value)> = None;
        if body.operation == GraceOp::Edit {
            let pre_item = self.read(|s| {
                let item = s.staged.get(id)?;
                if item.commands.contains_key(cmd_id) || item.resolution.is_some() || item.revision != body.expected_revision {
                    return None;
                }
                let resv = item.reservation.as_ref()?;
                if !resv.unconditional || resv.dispatch_at.is_none() || resv.consumed || is_dispatch_unresolved(s, item) {
                    return None;
                }
                Some(item.clone())
            });
            if let Some(cur_item) = pre_item {
                if let Some(Value::Object(patch)) = body.edited_input.clone().filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
                    let before_map = super::routes::effective_fields(&cur_item);
                    let mut after_map = before_map.clone();
                    for (k, v) in &patch {
                        after_map.insert(k.clone(), v.clone());
                    }
                    let update_tool = format!("{}__update_draft", cur_item.app);
                    if let StageKind::NativeDraft { draft_id: Some(ref draft_id) } = cur_item.kind {
                        if crate::boundary::facts(self, &update_tool).is_some() {
                            let mut next = cur_item.clone();
                            let update_args = json!({
                                "draft_id": draft_id,
                                "to": super::routes::addr_list(after_map.get("to")),
                                "cc": super::routes::addr_list(after_map.get("cc")),
                                "bcc": super::routes::addr_list(after_map.get("bcc")),
                                "subject": after_map.get("subject").and_then(Value::as_str).unwrap_or_default(),
                                "body": after_map.get("body").and_then(Value::as_str).unwrap_or_default(),
                            });
                            if let Err(why) = self.update_staged_draft(&mut next, &update_args, &by).await? {
                                return Ok(GraceCommandResult::Conflict(json!({ "error": why })));
                            }
                            prepared_native_edit = Some((next, Value::Object(before_map), Value::Object(after_map)));
                        }
                    }
                }
            }
        }

        let id_s = id.to_string();
        let cmd_s = cmd_id.to_string();
        let digest_s = req_digest.clone();
        let by_s = by.clone();
        let op = body.operation;
        let expected_rev = body.expected_revision;
        let edited_input = body.edited_input.clone();
        let native_edit_for_tx = prepared_native_edit.as_ref().map(|(st, _, _)| st.clone());

        #[allow(clippy::large_enum_variant)]
        enum AfterCommit {
            Done(Value),
            EditedDone { receipt: Value, person: String, run: String, id: String, sentence: String, before: Value, after: Value },
            DispatchNow { item: Box<StagedItem>, reservation_id: String, operation_id: String, generation: u64, mandate_rule_id: Option<String> },
        }

        let out = self
            .try_emit_all::<AfterCommit, Value>(move |s| {
                let Some(item) = s.staged.get(&id_s) else {
                    return CheckedPlan::Conflict(json!({ "error": "no such staged item" }));
                };
                if let Some(prev) = item.commands.get(&cmd_s) {
                    if prev.request_digest == digest_s {
                        return CheckedPlan::Replay(AfterCommit::Done(prev.receipt.clone()));
                    }
                    return CheckedPlan::Conflict(json!({ "error": "command_id reused with different request payload", "command_id": cmd_s }));
                }
                if item.resolution.is_some() {
                    return CheckedPlan::Conflict(json!({ "error": "staged item already resolved", "outcome": item.resolution }));
                }
                let Some(resv) = item.reservation.as_ref().filter(|r| r.unconditional && r.dispatch_at.is_some()) else {
                    return CheckedPlan::Conflict(json!({ "error": "staged item is not in an undo grace window" }));
                };
                if item.revision != expected_rev {
                    return CheckedPlan::Conflict(json!({ "error": "stale expected_revision", "expected": expected_rev, "current": item.revision }));
                }
                let unresolved = is_dispatch_unresolved(s, item);
                match op {
                    GraceOp::Cancel => {
                        let mut evs = Vec::new();
                        if !resv.cancelled && !resv.consumed {
                            evs.push((
                                by_s.clone(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id_s.clone(),
                                    reservation_id: resv.reservation_id.clone(),
                                    reason: "cancelled_during_grace_window".into(),
                                    at: now,
                                }),
                            ));
                        }
                        if unresolved {
                            let receipt = json!({ "id": id_s, "operation": "cancel", "cancelled": true, "dispatch_unresolved": true });
                            evs.push((
                                by_s.clone(),
                                Ev::Staged(Change::ConditionCommandRecorded {
                                    id: id_s.clone(),
                                    command_id: cmd_s.clone(),
                                    request_digest: digest_s.clone(),
                                    receipt: receipt.clone(),
                                }),
                            ));
                            return CheckedPlan::Emit(evs, AfterCommit::Done(receipt));
                        }
                        evs.push((by_s.clone(), Ev::Staged(Change::Resolved { id: id_s.clone(), outcome: Resolution::Discarded, by: by_s.clone(), grant_id: None })));
                        let receipt = json!({ "id": id_s, "operation": "cancel", "cancelled": true, "outcome": "discarded" });
                        evs.push((
                            by_s.clone(),
                            Ev::Staged(Change::ConditionCommandRecorded {
                                id: id_s.clone(),
                                command_id: cmd_s.clone(),
                                request_digest: digest_s.clone(),
                                receipt: receipt.clone(),
                            }),
                        ));
                        CheckedPlan::Emit(evs, AfterCommit::Done(receipt))
                    }
                    GraceOp::SendNow => {
                        if unresolved || resv.consumed {
                            return CheckedPlan::Conflict(json!({ "error": "dispatch already in progress" }));
                        }
                        let next_rev = item.revision.saturating_add(1);
                        let new_resv_id = new_id("resv");
                        let new_op_id = new_id("op");
                        let next_gen = resv.generation.saturating_add(1);
                        let receipt = json!({
                            "id": id_s,
                            "operation": "send_now",
                            "revision": next_rev,
                            "reservation_id": new_resv_id,
                            "operation_id": new_op_id,
                        });
                        let evs = vec![
                            (
                                by_s.clone(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id_s.clone(),
                                    reservation_id: resv.reservation_id.clone(),
                                    reason: "superseded_by_send_now".into(),
                                    at: now,
                                }),
                            ),
                            (
                                by_s.clone(),
                                Ev::Staged(Change::EffectReserved {
                                    id: id_s.clone(),
                                    reservation_id: new_resv_id.clone(),
                                    operation_id: new_op_id.clone(),
                                    generation: next_gen,
                                    approval_revision: next_rev,
                                    by: by_s.clone(),
                                    reserved_at: now,
                                    unconditional: true,
                                    dispatch_at: None,
                                    mandate_rule_id: resv.mandate_rule_id.clone(),
                                }),
                            ),
                            (by_s.clone(), Ev::Staged(Change::ConditionCommandRecorded { id: id_s.clone(), command_id: cmd_s.clone(), request_digest: digest_s.clone(), receipt })),
                        ];
                        CheckedPlan::Emit(
                            evs,
                            AfterCommit::DispatchNow {
                                item: Box::new(item.clone()),
                                reservation_id: new_resv_id,
                                operation_id: new_op_id,
                                generation: next_gen,
                                mandate_rule_id: resv.mandate_rule_id.clone(),
                            },
                        )
                    }
                    GraceOp::Edit => {
                        if unresolved || resv.consumed {
                            return CheckedPlan::Conflict(json!({ "error": "dispatch already in progress" }));
                        }
                        let Some(Value::Object(patch)) = edited_input.clone().filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) else {
                            return CheckedPlan::Conflict(json!({ "error": "edited_input object is required for edit" }));
                        };
                        let before_map = super::routes::effective_fields(item);
                        let mut after_map = before_map.clone();
                        for (k, v) in &patch {
                            after_map.insert(k.clone(), v.clone());
                        }
                        let restaged_id = new_id("staged");
                        let mut restaged = if let Some(ref pre) = native_edit_for_tx {
                            pre.clone()
                        } else {
                            let mut next_input = item.input.clone();
                            if let Some(base) = next_input.as_object_mut() {
                                for (k, v) in patch {
                                    base.insert(k, v);
                                }
                            } else {
                                next_input = Value::Object(patch);
                            }
                            let mut r = item.clone();
                            for addr in crate::tools::addresses_in(&next_input.to_string()) {
                                if !r.provenance.iter().any(|p| p.destination.eq_ignore_ascii_case(&addr)) {
                                    r.provenance.push(DestinationProvenance { destination: addr, source: "Edited by you before sending".into() });
                                }
                            }
                            let a = Action {
                                run: item.run.clone(),
                                call_id: restaged_id.clone(),
                                step_id: restaged_id.clone(),
                                tool: item.tool.clone(),
                                input: next_input.clone(),
                                issuer: crate::boundary::Issuer::Model,
                            };
                            r.input = next_input;
                            r.hash = Some(crate::boundary::shown_hash(&a, None));
                            r
                        };
                        restaged.id = restaged_id.clone();
                        restaged.created_at = now;
                        restaged.resolution = None;
                        restaged.grant_id = None;
                        restaged.reservation = None;
                        restaged.dispatch_attempt = None;
                        restaged.revision = 0;
                        restaged.commands.clear();
                        let receipt = json!({
                            "id": id_s,
                            "operation": "edit",
                            "outcome": "edited",
                            "restaged_id": restaged_id,
                        });
                        let evs = vec![
                            (
                                by_s.clone(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id_s.clone(),
                                    reservation_id: resv.reservation_id.clone(),
                                    reason: "edited_during_grace_window".into(),
                                    at: now,
                                }),
                            ),
                            (by_s.clone(), Ev::Staged(Change::Resolved { id: id_s.clone(), outcome: Resolution::Edited, by: by_s.clone(), grant_id: None })),
                            (by_s.clone(), Ev::Staged(Change::Created(Box::new(restaged)))),
                            (
                                by_s.clone(),
                                Ev::Staged(Change::ConditionCommandRecorded {
                                    id: id_s.clone(),
                                    command_id: cmd_s.clone(),
                                    request_digest: digest_s.clone(),
                                    receipt: receipt.clone(),
                                }),
                            ),
                        ];
                        CheckedPlan::Emit(
                            evs,
                            AfterCommit::EditedDone {
                                receipt,
                                person: item.person.clone(),
                                run: item.run.clone(),
                                id: item.id.clone(),
                                sentence: item.sentence.clone(),
                                before: Value::Object(before_map),
                                after: Value::Object(after_map),
                            },
                        )
                    }
                }
            })
            .await?;

        match out {
            WriteOutcome::Conflict(v) => Ok(GraceCommandResult::Conflict(v)),
            WriteOutcome::Replayed(AfterCommit::Done(v)) | WriteOutcome::Committed { receipt: AfterCommit::Done(v), .. } => Ok(GraceCommandResult::Ok(v)),
            WriteOutcome::Replayed(AfterCommit::EditedDone { receipt, .. }) => Ok(GraceCommandResult::Ok(receipt)),
            WriteOutcome::Committed { receipt: AfterCommit::EditedDone { receipt, person, run, id, sentence, before, after }, .. } => {
                self.observe_edit(&person, &run, &id, &sentence, &before, &after).await;
                Ok(GraceCommandResult::Ok(receipt))
            }
            WriteOutcome::Committed { receipt: AfterCommit::DispatchNow { item, reservation_id, operation_id, generation, mandate_rule_id }, .. }
            | WriteOutcome::Replayed(AfterCommit::DispatchNow { item, reservation_id, operation_id, generation, mandate_rule_id }) => {
                let resv_id = reservation_id.clone();
                let binding = DispatchBinding { staged_id: item.id.clone(), reservation_id, operation_id, generation, account_slot: None, connection_generation: None };
                match Box::pin(self.send_staged_authorized(&item, &by, StagedAuth::ScopedReservation(binding))).await? {
                    Sent::Done => {
                        let mut evs =
                            vec![("kernel", Ev::Staged(Change::Resolved { id: item.id.clone(), outcome: Resolution::Sent, by: by.clone(), grant_id: item.grant_id.clone() }))];
                        if let Some(rid) = mandate_rule_id {
                            evs.push(("kernel", Ev::Rule(crate::rules::Change::Used { id: rid, run: item.run.clone(), call_id: item.id.clone() })));
                        }
                        self.emit_all(evs).await?;
                        Ok(GraceCommandResult::Ok(json!({ "id": item.id, "operation": "send_now", "outcome": Resolution::Sent, "sent": true, "executed": true })))
                    }
                    Sent::Changed(again) => {
                        self.emit("kernel", Ev::Staged(Change::Resolved { id: item.id.clone(), outcome: Resolution::Edited, by: by.clone(), grant_id: None })).await?;
                        Ok(GraceCommandResult::Ok(json!({ "id": item.id, "operation": "send_now", "outcome": Resolution::Edited, "sent": false, "staged_again": again })))
                    }
                    Sent::NotDone(why) => {
                        let unresolved = self.read(|s| s.staged.get(&item.id).is_some_and(|cur| is_dispatch_unresolved(s, cur)));
                        if !unresolved {
                            let _ = self
                                .emit(
                                    "kernel",
                                    Ev::Staged(Change::ReservationCancelled {
                                        id: item.id.clone(),
                                        reservation_id: resv_id,
                                        reason: format!("dispatch_failed: {why}"),
                                        at: Utc::now(),
                                    }),
                                )
                                .await;
                        }
                        Ok(GraceCommandResult::Ok(json!({ "id": item.id, "operation": "send_now", "sent": false, "executed": false, "why": why })))
                    }
                }
            }
        }
    }
}

/// `POST /v1/staged/{id}/grace`: cancel or send immediately during a standing-mandate undo grace window.
pub async fn grace_route(
    axum::extract::State(k): axum::extract::State<Arc<Kernel>>,
    crate::extract::Caller(p): crate::extract::Caller,
    axum::extract::Path(id): axum::extract::Path<String>,
    crate::extract::Body(body): crate::extract::Body<GraceCommandBody>,
) -> Response {
    let owner = k.read(|s| s.staged.get(&id).map(|i| i.person.clone()));
    match owner {
        None => return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "no such staged item" }))).into_response(),
        Some(who) if who != p.id => return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not your staged item" }))).into_response(),
        Some(_) => {}
    }
    match k.handle_grace_command(&id, &p.id, body).await {
        Ok(GraceCommandResult::Ok(v)) => axum::Json(v).into_response(),
        Ok(GraceCommandResult::Conflict(v)) => (StatusCode::CONFLICT, axum::Json(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "error": e.to_string() }))).into_response(),
    }
}
