//! Conditional staged card view (`GET /v1/staged`) and checked command API
//! (`POST /v1/staged/{id}/condition`, Revision 2 §1.3).

use super::condition::{command_digest, ConditionCommandBody, ConditionOp};
use super::plan::conditional_deadline;
use super::send::{Claim, Sent};
use super::{Change, Resolution, StagedItem};
use crate::commit::WriteOutcome;
use crate::events::Ev;
use crate::kernel::{new_id, CheckedPlan, Kernel};
use crate::state::State;
use anyhow::Result;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::sync::Arc;

/// Safe, non-secret `condition` projection returned on `GET /v1/staged` for
/// conditional planned sends. Never exposes raw cursors or credentials.
pub(crate) fn condition_view(s: &State, item: &StagedItem) -> Option<Value> {
    let plan = item.plan.as_ref()?;
    if !plan.unless_reply {
        return None;
    }
    let dispatch_unresolved = is_dispatch_unresolved(s, item);
    let state_str = if dispatch_unresolved {
        "dispatch_unresolved"
    } else if plan.hold.is_some() {
        "held"
    } else if plan.approved_by.is_some() {
        "approved_waiting"
    } else {
        "awaiting_approval"
    };
    let deadline_at = item.condition_deadline.or_else(|| plan.hold.as_ref().map(|h| h.deadline_at)).unwrap_or_else(|| conditional_deadline(plan.at));
    let mut allowed: Vec<&'static str> = Vec::new();
    if !dispatch_unresolved {
        if plan.approved_by.is_none() {
            allowed.push("approve");
        } else if plan.hold.is_some() {
            allowed.push("renew_verification");
            allowed.push("authorize_unconditional");
        } else {
            allowed.push("authorize_unconditional");
        }
        allowed.push("cancel");
    } else {
        allowed.push("cancel");
    }
    let last_observation = item.condition.as_ref().and_then(|c| c.bound_sources.iter().filter_map(|b| s.observation.get(&b.binding_id).and_then(|f| f.last_complete_at)).max());
    let dests: Vec<&str> = item.provenance.iter().map(|p| p.destination.as_str()).collect();
    Some(json!({
        "revision": item.revision,
        "state": state_str,
        "approved_scope": {
            "app": item.app,
            "tool": item.tool,
            "destinations": dests,
            "thread": plan.thread,
            "work": plan.work,
        },
        "cutoff": plan.at,
        "next_check": if plan.hold.is_none() && plan.approved_by.is_some() { Some(plan.at) } else { None },
        "expires_at": deadline_at,
        "hold_reason": plan.hold.as_ref().map(|h| h.reason.as_str()),
        "last_observation": last_observation,
        "bound_source_count": item.condition.as_ref().map_or(0, |c| c.bound_sources.len()),
        "dispatch_unresolved": dispatch_unresolved,
        "allowed_actions": allowed,
    }))
}

/// Whether a dispatch attempt was committed for `item` and its `Ev::Intent`
/// has not yet recorded a terminal (known) result.
pub(crate) fn is_dispatch_unresolved(s: &State, item: &StagedItem) -> bool {
    let Some(ref attempt) = item.dispatch_attempt else { return false };
    s.runs.get(&item.run).and_then(|r| r.intents.get(&attempt.intent_key)).is_none_or(|i| i.result.as_ref().is_none_or(|res| res.status == "unknown"))
}

/// Result of handling `POST /v1/staged/{id}/condition`.
pub(crate) enum ConditionCommandResult {
    Ok(Value),
    Conflict(Value),
}

impl Kernel {
    /// Handle an authenticated conditional-send command using the checked writer:
    /// - Identical `command_id` + digest returns the committed receipt idempotently.
    /// - Reused `command_id` with changed bytes or stale `expected_revision` conflicts (`409`).
    /// - `authorize_unconditional` blocks while dispatch is unresolved, revokes any
    ///   old conditional reservation, creates a single bounded unconditional reservation,
    ///   and executes once through `send_staged_with_reservation` (never a standing grant).
    pub(crate) async fn handle_condition_command(self: &Arc<Self>, id: &str, person_id: &str, body: ConditionCommandBody) -> Result<ConditionCommandResult> {
        let cmd_id = body.command_id.trim();
        if cmd_id.is_empty() {
            return Ok(ConditionCommandResult::Conflict(json!({ "error": "command_id is required" })));
        }
        let Some(_claim) = Claim::take(id) else {
            return Ok(ConditionCommandResult::Conflict(json!({ "error": "staged item is currently busy" })));
        };
        let req_digest = command_digest(id, body.expected_revision, body.operation);
        let by = format!("person:{person_id}");
        let now: DateTime<Utc> = Utc::now();
        let id_s = id.to_string();
        let cmd_s = cmd_id.to_string();
        let digest_s = req_digest.clone();
        let by_s = by.clone();
        let op = body.operation;
        let expected_rev = body.expected_revision;
        let k_ref = self.clone();

        enum AfterCommit {
            Done(Value),
            DispatchUnconditional { item: Box<StagedItem>, reservation_id: String, operation_id: String, generation: u64 },
        }

        let out = self
            .try_emit_all::<AfterCommit, Value>(move |s| {
                let Some(item) = s.staged.get(&id_s) else {
                    return CheckedPlan::Conflict(json!({ "error": "no such staged item" }));
                };
                // Command-ID idempotency check first: exact replay returns committed receipt; changed bytes conflict.
                if let Some(prev) = item.commands.get(&cmd_s) {
                    if prev.request_digest == digest_s {
                        return CheckedPlan::Replay(AfterCommit::Done(prev.receipt.clone()));
                    }
                    return CheckedPlan::Conflict(json!({ "error": "command_id reused with different request payload", "command_id": cmd_s }));
                }
                if item.resolution.is_some() {
                    return CheckedPlan::Conflict(json!({ "error": "staged item already resolved", "outcome": item.resolution }));
                }
                let Some(plan) = item.plan.as_ref() else {
                    return CheckedPlan::Conflict(json!({ "error": "staged item is not a planned send" }));
                };
                if !plan.unless_reply {
                    return CheckedPlan::Conflict(json!({ "error": "staged item is not a conditional send" }));
                }
                if item.revision != expected_rev {
                    return CheckedPlan::Conflict(json!({ "error": "stale expected_revision", "expected": expected_rev, "current": item.revision }));
                }
                let unresolved = is_dispatch_unresolved(s, item);
                match op {
                    ConditionOp::Approve => {
                        if plan.approved_by.is_some() {
                            return CheckedPlan::Conflict(json!({ "error": "conditional plan already approved", "revision": item.revision }));
                        }
                        let next_rev = item.revision.saturating_add(1);
                        let mut evs = vec![(by_s.clone(), Ev::Staged(Change::Approved { id: id_s.clone(), by: by_s.clone(), input: None, hash: item.hash.clone() }))];
                        if let Some(cond) = k_ref.build_reply_condition_bound(s, item, next_rev) {
                            evs.push((
                                "kernel".into(),
                                Ev::Staged(Change::ConditionBound { id: id_s.clone(), revision: next_rev, condition: Box::new(cond), deadline_at: conditional_deadline(plan.at) }),
                            ));
                        }
                        let receipt = json!({ "id": id_s, "operation": "approve", "revision": next_rev, "approved": true, "sent": false });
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
                    ConditionOp::RenewVerification => {
                        if plan.approved_by.is_none() {
                            return CheckedPlan::Conflict(json!({ "error": "approve the conditional plan before renewing verification" }));
                        }
                        if unresolved {
                            return CheckedPlan::Conflict(json!({ "error": "dispatch is currently unresolved; reconcile before renewing" }));
                        }
                        let next_rev = item.revision.saturating_add(1);
                        // Revision 2 §1.1: renewed check starts a fresh 1-hour window at max(now, plan.at).
                        let anchor = now.max(plan.at);
                        let deadline_at = conditional_deadline(anchor);
                        let receipt = json!({ "id": id_s, "operation": "renew_verification", "revision": next_rev, "deadline_at": deadline_at, "held": false });
                        let mut evs =
                            vec![(by_s.clone(), Ev::Staged(Change::ConditionRenewed { id: id_s.clone(), revision: next_rev, by: by_s.clone(), deadline_at, renewed_at: now }))];
                        if item.condition.is_none() {
                            if let Some(cond) = k_ref.build_reply_condition_bound(s, item, next_rev) {
                                evs.push(("kernel".into(), Ev::Staged(Change::ConditionBound { id: id_s.clone(), revision: next_rev, condition: Box::new(cond), deadline_at })));
                            }
                        }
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
                    ConditionOp::AuthorizeUnconditional => {
                        if unresolved {
                            return CheckedPlan::Conflict(json!({ "error": "cannot authorize unconditional send while a dispatch attempt is unresolved" }));
                        }
                        let next_rev = item.revision.saturating_add(1);
                        let reservation_id = new_id("resv");
                        let operation_id = new_id("op");
                        let generation = item.reservation.as_ref().map_or(1, |r| r.generation.saturating_add(1));
                        let mut evs = Vec::new();
                        if let Some(old) = item.reservation.as_ref().filter(|r| !r.cancelled && !r.consumed) {
                            evs.push((
                                by_s.clone(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id_s.clone(),
                                    reservation_id: old.reservation_id.clone(),
                                    reason: "superseded_by_unconditional_authorization".into(),
                                    at: now,
                                }),
                            ));
                        }
                        evs.push((
                            by_s.clone(),
                            Ev::Staged(Change::EffectReserved {
                                id: id_s.clone(),
                                reservation_id: reservation_id.clone(),
                                operation_id: operation_id.clone(),
                                generation,
                                approval_revision: next_rev,
                                by: by_s.clone(),
                                reserved_at: now,
                                unconditional: true,
                                dispatch_at: None,
                                mandate_rule_id: None,
                            }),
                        ));
                        let receipt = json!({
                            "id": id_s,
                            "operation": "authorize_unconditional",
                            "revision": next_rev,
                            "reservation_id": reservation_id,
                            "operation_id": operation_id,
                            "unconditional": true,
                        });
                        evs.push((
                            by_s.clone(),
                            Ev::Staged(Change::ConditionCommandRecorded { id: id_s.clone(), command_id: cmd_s.clone(), request_digest: digest_s.clone(), receipt }),
                        ));
                        CheckedPlan::Emit(evs, AfterCommit::DispatchUnconditional { item: Box::new(item.clone()), reservation_id, operation_id, generation })
                    }
                    ConditionOp::Cancel => {
                        let mut evs = Vec::new();
                        if let Some(old) = item.reservation.as_ref().filter(|r| !r.cancelled && !r.consumed) {
                            evs.push((
                                by_s.clone(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id_s.clone(),
                                    reservation_id: old.reservation_id.clone(),
                                    reason: "cancelled_by_owner".into(),
                                    at: now,
                                }),
                            ));
                        }
                        if unresolved {
                            let receipt = json!({
                                "id": id_s,
                                "operation": "cancel",
                                "cancelled_pending": true,
                                "dispatch_unresolved": true,
                                "reconciliation_required": true,
                            });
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
                        let receipt = json!({ "id": id_s, "operation": "cancel", "outcome": Resolution::Discarded, "cancelled": true, "sent": false });
                        evs.push((by_s.clone(), Ev::Staged(Change::Resolved { id: id_s.clone(), outcome: Resolution::Discarded, by: by_s.clone(), grant_id: None })));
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
                }
            })
            .await?;

        match out {
            WriteOutcome::Conflict(err_val) => Ok(ConditionCommandResult::Conflict(err_val)),
            WriteOutcome::Committed { receipt: AfterCommit::Done(v), .. } | WriteOutcome::Replayed(AfterCommit::Done(v)) => Ok(ConditionCommandResult::Ok(v)),
            WriteOutcome::Committed { receipt: AfterCommit::DispatchUnconditional { item, reservation_id, operation_id, generation }, .. }
            | WriteOutcome::Replayed(AfterCommit::DispatchUnconditional { item, reservation_id, operation_id, generation }) => {
                let binding =
                    self.bind_staged_dispatch_account(&item, crate::boundary::DispatchBinding::new(item.id.clone(), reservation_id.clone(), operation_id.clone(), generation));
                let send_res = Box::pin(self.send_staged_authorized(&item, &by, super::StagedAuth::ScopedReservation(binding))).await;
                let cancel_if_unexecuted = |sid: String, rid: String| async move {
                    let _ = self
                        .try_emit_all::<(), ()>(|s| {
                            let Some(cur) = s.staged.get(&sid) else { return CheckedPlan::Replay(()) };
                            if cur.resolution.is_some() || is_dispatch_unresolved(s, cur) {
                                return CheckedPlan::Replay(());
                            }
                            if cur.reservation.as_ref().is_some_and(|r| r.reservation_id == rid && !r.cancelled) {
                                CheckedPlan::Emit(
                                    vec![(
                                        "kernel".into(),
                                        Ev::Staged(Change::ReservationCancelled {
                                            id: sid.clone(),
                                            reservation_id: rid.clone(),
                                            reason: "dispatch_not_executed".into(),
                                            at: Utc::now(),
                                        }),
                                    )],
                                    (),
                                )
                            } else {
                                CheckedPlan::Replay(())
                            }
                        })
                        .await;
                };
                match send_res {
                    Ok(Sent::Done) => {
                        self.emit("kernel", Ev::Staged(Change::Resolved { id: item.id.clone(), outcome: Resolution::Sent, by: by.clone(), grant_id: None })).await?;
                        Ok(ConditionCommandResult::Ok(json!({
                            "id": item.id,
                            "operation": "authorize_unconditional",
                            "reservation_id": reservation_id,
                            "operation_id": operation_id,
                            "outcome": Resolution::Sent,
                            "sent": true,
                            "executed": true,
                        })))
                    }
                    Ok(Sent::Changed(again)) => {
                        cancel_if_unexecuted(item.id.clone(), reservation_id.clone()).await;
                        self.emit("kernel", Ev::Staged(Change::Resolved { id: item.id.clone(), outcome: Resolution::Edited, by: by.clone(), grant_id: None })).await?;
                        Ok(ConditionCommandResult::Ok(json!({
                            "id": item.id,
                            "operation": "authorize_unconditional",
                            "outcome": Resolution::Edited,
                            "sent": false,
                            "executed": false,
                            "staged_again": again,
                        })))
                    }
                    Ok(Sent::NotDone(why)) => {
                        cancel_if_unexecuted(item.id.clone(), reservation_id.clone()).await;
                        Ok(ConditionCommandResult::Ok(json!({
                            "id": item.id,
                            "operation": "authorize_unconditional",
                            "reservation_id": reservation_id,
                            "sent": false,
                            "executed": false,
                            "why": why,
                        })))
                    }
                    Err(e) => {
                        cancel_if_unexecuted(item.id.clone(), reservation_id.clone()).await;
                        Err(e)
                    }
                }
            }
        }
    }
}

/// `POST /v1/staged/{id}/condition`: authenticated owner command endpoint for
/// conditional staged sends (`approve`, `renew_verification`,
/// `authorize_unconditional`, `cancel`).
pub async fn condition_route(
    axum::extract::State(k): axum::extract::State<Arc<Kernel>>,
    crate::extract::Caller(p): crate::extract::Caller,
    axum::extract::Path(id): axum::extract::Path<String>,
    crate::extract::Body(body): crate::extract::Body<ConditionCommandBody>,
) -> Response {
    let owner = k.read(|s| s.staged.get(&id).map(|i| i.person.clone()));
    match owner {
        None => return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "no such staged item" }))).into_response(),
        Some(who) if who != p.id => return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not your staged item" }))).into_response(),
        Some(_) => {}
    }
    match k.handle_condition_command(&id, &p.id, body).await {
        Ok(ConditionCommandResult::Ok(v)) => axum::Json(v).into_response(),
        Ok(ConditionCommandResult::Conflict(v)) => (StatusCode::CONFLICT, axum::Json(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "error": e.to_string() }))).into_response(),
    }
}
