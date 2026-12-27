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
}

pub(crate) enum GraceCommandResult {
    Ok(Value),
    Conflict(Value),
}

impl Kernel {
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
        Ok((id, dispatch_at))
    }

    /// Sweep and dispatch grace-window reservations whose `dispatch_at` has elapsed.
    /// Re-verifies the standing mandate rule is still live; revoked/expired mandates
    /// cancel the reservation without dispatching.
    pub(crate) async fn dispatch_grace_due(self: &Arc<Self>, now: DateTime<Utc>) {
        let due = self.read(|s| s.staged.grace_due(now));
        for item in due {
            let Some(_claim) = Claim::take(&item.id) else { continue };
            let snapshot = self.read(|s| {
                let cur = s.staged.get(&item.id)?.clone();
                if cur.resolution.is_some() {
                    return None;
                }
                let resv = cur.reservation.clone()?;
                if resv.consumed || resv.cancelled || !resv.unconditional || resv.dispatch_at.is_none_or(|at| at > now) {
                    return None;
                }
                let mandate_live = resv.mandate_rule_id.as_deref().is_none_or(|rid| s.rules.get(rid).is_some_and(|r| r.live_at(now)));
                Some((cur, resv, mandate_live))
            });
            let Some((fresh_item, resv, mandate_live)) = snapshot else { continue };
            let id = fresh_item.id.clone();
            if !mandate_live {
                let _ = self
                    .emit_all(vec![
                        (
                            "kernel",
                            Ev::Staged(Change::ReservationCancelled { id: id.clone(), reservation_id: resv.reservation_id.clone(), reason: "mandate_revoked".into(), at: now }),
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
                    let _ = self
                        .emit(
                            "kernel",
                            Ev::Staged(Change::ReservationCancelled { id, reservation_id: resv.reservation_id.clone(), reason: format!("dispatch_failed: {why}"), at: now }),
                        )
                        .await;
                }
                Err(e) => {
                    tracing::warn!("grace dispatch {id} failed: {e:#}");
                    let _ = self
                        .emit(
                            "kernel",
                            Ev::Staged(Change::ReservationCancelled { id, reservation_id: resv.reservation_id.clone(), reason: format!("dispatch_error: {e:#}"), at: now }),
                        )
                        .await;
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
        let id_s = id.to_string();
        let cmd_s = cmd_id.to_string();
        let digest_s = req_digest.clone();
        let by_s = by.clone();
        let op = body.operation;
        let expected_rev = body.expected_revision;
        let edited_input = body.edited_input.clone();

        enum AfterCommit {
            Done(Value),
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
                        let mut next_input = item.input.clone();
                        if let Some(base) = next_input.as_object_mut() {
                            for (k, v) in patch {
                                base.insert(k, v);
                            }
                        } else {
                            next_input = Value::Object(patch);
                        }
                        let restaged_id = new_id("staged");
                        let a = Action {
                            run: item.run.clone(),
                            call_id: restaged_id.clone(),
                            step_id: restaged_id.clone(),
                            tool: item.tool.clone(),
                            input: next_input.clone(),
                            issuer: crate::boundary::Issuer::Model,
                        };
                        let mut restaged = item.clone();
                        restaged.id = restaged_id.clone();
                        restaged.input = next_input;
                        restaged.created_at = now;
                        restaged.resolution = None;
                        restaged.grant_id = None;
                        restaged.hash = Some(crate::boundary::shown_hash(&a, None));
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
                        CheckedPlan::Emit(evs, AfterCommit::Done(receipt))
                    }
                }
            })
            .await?;

        match out {
            WriteOutcome::Conflict(v) => Ok(GraceCommandResult::Conflict(v)),
            WriteOutcome::Replayed(AfterCommit::Done(v)) | WriteOutcome::Committed { receipt: AfterCommit::Done(v), .. } => Ok(GraceCommandResult::Ok(v)),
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
