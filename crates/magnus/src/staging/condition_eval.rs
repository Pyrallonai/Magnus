//! Production wiring for conditional send source binding, `evaluate()` snapshot
//! construction, conditional dispatch execution, and final boundary fencing
//! (Revision 2 §1.1–§1.3).

use super::condition::{
    evaluate, BoundSource, ConditionDecision, ConditionSnapshot, CoverageProofV1, CutoffRule, PositiveReply, ReplyConditionV1, SourceObservation, UnknownReason,
};
use super::condition_routes::is_dispatch_unresolved;
use super::plan::conditional_deadline;
use super::send::{Claim, Sent};
use super::{Change, Resolution, StagedItem};
use crate::boundary::DispatchBinding;
use crate::commit::WriteOutcome;
use crate::events::{ConnectionLifecycle, Ev};
use crate::kernel::{new_id, CheckedPlan, Kernel};
use crate::observation::FeedKey;
use crate::state::State;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Marker `adapter_kind` for legacy tool-based watches without a native `ObserveV1` descriptor.
pub(crate) const LEGACY_TOOL_WATCH_ADAPTER: &str = "legacy_tool_watch";

fn digest_hex(raw: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(raw.as_bytes())))
}

fn verify_bound_condition_and_item<'a>(s: &'a State, b: &DispatchBinding, resend: bool) -> std::result::Result<&'a StagedItem, &'static str> {
    let valid_resv = if resend {
        s.staged.has_resendable_reservation(&b.staged_id, &b.reservation_id, &b.operation_id, b.generation)
    } else {
        s.staged.has_active_reservation(&b.staged_id, &b.reservation_id, &b.operation_id, b.generation)
    };
    if !valid_resv {
        return Err("staged dispatch reservation was invalidated before intent commit");
    }
    let Some(item) = s.staged.get(&b.staged_id) else {
        return Err("staged item no longer exists");
    };
    if item.resolution.is_some() {
        return Err("staged item was resolved before intent commit");
    }
    if !resend && is_dispatch_unresolved(s, item) {
        if let Some(prev) = &item.dispatch_attempt {
            if prev.attempt_generation != b.generation {
                return Err("prior dispatch attempt is unresolved; reconcile before retrying");
            }
        }
    }
    if let Some(resv) = &item.reservation {
        if resv.unconditional {
            if !resend {
                if let Some(at) = resv.dispatch_at {
                    if Utc::now() < at {
                        return Err("grace window has not elapsed yet");
                    }
                }
            }
            if let Some(ref rule_id) = resv.mandate_rule_id {
                if !s.rules.get(rule_id).is_some_and(|r| r.live()) {
                    return Err("standing mandate rule is no longer active");
                }
            }
        } else {
            let Some(cond) = &item.condition else {
                return Err("conditional reservation is missing its bound condition");
            };
            if cond.bound_sources.is_empty() {
                return Err("conditional reservation has no bound sources");
            }
            for src in &cond.bound_sources {
                if src.adapter_kind == LEGACY_TOOL_WATCH_ADAPTER {
                    return Err("legacy watch feed cannot authorize strict conditional dispatch");
                }
                if !s.connections.is_active_generation(&cond.owner, &src.connector, &src.slot, src.connection_generation) {
                    return Err("bound connection generation changed before intent commit");
                }
                if let Some(feed) = s.observation.get(&src.binding_id) {
                    if !feed.gaps_affecting(cond.start_at).is_empty() || !feed.latest_page_strict_ok {
                        return Err("bound observation feed recorded a coverage gap before intent commit");
                    }
                } else {
                    return Err("bound observation feed has no committed coverage");
                }
            }
        }
    }
    Ok(item)
}

/// Final atomic boundary fence rechecked inside `try_emit_all` right before
/// committing `Ev::Intent` and `Change::DispatchAttempted` (Revision 2 §1.3).
#[cfg(test)]
pub(crate) fn verify_dispatch_fence(s: &State, b: &DispatchBinding) -> std::result::Result<(), &'static str> {
    verify_bound_condition_and_item(s, b, false).map(|_| ())
}

/// Checked fence for EVERY bound transmission (initial send AND recovery resend).
/// Returns the `attempt_generation` to persist in `Change::DispatchAttempted`:
/// - initial (`!resend`): `b.generation`
/// - recovery (`resend`): `prev.attempt_generation + 1`, ONLY if reservation,
///   connection generations, coverage, and unresolved state remain valid.
pub(crate) fn verify_dispatch_fence_for_attempt(s: &State, b: &DispatchBinding, resend: bool) -> std::result::Result<u64, &'static str> {
    let item = verify_bound_condition_and_item(s, b, resend)?;
    if !resend {
        return Ok(b.generation);
    }
    let next_gen = item.dispatch_attempt.as_ref().map_or(b.generation, |prev| prev.attempt_generation.saturating_add(1));
    Ok(next_gen)
}

impl Kernel {
    /// Atomically verify the dispatch fence and commit `Change::DispatchAttempted`
    /// (plus `Ev::Intent` on initial transmission) for EVERY bound transmission,
    /// including recovery resends (Recovery §3 / Change 3).
    pub(crate) async fn commit_bound_dispatch_attempt(
        &self,
        b: &DispatchBinding,
        intent: Option<Ev>,
        intent_key: &str,
        resend: bool,
    ) -> anyhow::Result<std::result::Result<u64, &'static str>> {
        let committed_at = Utc::now();
        let key_s = intent_key.to_string();
        let res = self
            .try_emit_all::<u64, &'static str>(move |s| {
                let attempt_gen = match verify_dispatch_fence_for_attempt(s, b, resend) {
                    Ok(g) => g,
                    Err(why) => return CheckedPlan::Conflict(why),
                };
                let mut evs: Vec<(String, Ev)> = Vec::new();
                if let Some(ev) = intent.clone() {
                    evs.push(("kernel".into(), ev));
                }
                evs.push((
                    "kernel".into(),
                    Ev::Staged(Change::DispatchAttempted {
                        id: b.staged_id.clone(),
                        reservation_id: b.reservation_id.clone(),
                        operation_id: b.operation_id.clone(),
                        attempt_generation: attempt_gen,
                        intent_key: key_s.clone(),
                        at: committed_at,
                    }),
                ));
                CheckedPlan::Emit(evs, attempt_gen)
            })
            .await?;
        Ok(match res {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(receipt),
            WriteOutcome::Conflict(why) => Err(why),
        })
    }
}

impl Kernel {
    /// Resolve concrete [`BoundSource`] entries from live connector config and
    /// versioned connection state for a conditional staged send.
    pub(crate) fn resolve_bound_sources(&self, s: &State, item: &StagedItem) -> Vec<BoundSource> {
        let Some(plan) = item.plan.as_ref() else { return Vec::new() };
        let apps = self.reply_apps_in(s, &item.person, &item.app, plan.work.as_deref());
        let mut sources = Vec::new();
        for c in self.connectors_in(s) {
            if !apps.iter().any(|a| crate::open_work::same_app(Some(&c.name), a)) {
                continue;
            }
            let Some(account) = self.watch_account_in(s, &c, &item.person) else {
                continue;
            };
            let slot = account.slot_name().to_string();
            let owner = account.owner.key();
            let conn = s.connections.get(&owner, &c.name, &slot);
            for w in &c.watch {
                if let Some(desc) = &w.observation {
                    let Some(rec) = conn.filter(|r| r.lifecycle == ConnectionLifecycle::Active) else {
                        continue;
                    };
                    let Some(subject_ref) = rec.subject_ref.clone() else {
                        continue;
                    };
                    let key = FeedKey::from_descriptor(&owner, &c.name, &slot, rec.generation, &subject_ref, desc);
                    sources.push(BoundSource {
                        connector: c.name.clone(),
                        slot: slot.clone(),
                        connection_generation: rec.generation,
                        subject_ref,
                        source_id: desc.source_id.clone(),
                        binding_id: key.binding_id(),
                        selector_revision: rec.selector_revision,
                        adapter_kind: desc.adapter_kind.clone(),
                        advertised_predicates: desc.supported_predicates.clone(),
                    });
                } else if w.poll_minutes.is_some() {
                    let Some(rec) = conn else { continue };
                    let Some(subject_ref) = rec.subject_ref.clone() else { continue };
                    sources.push(BoundSource {
                        connector: c.name.clone(),
                        slot: slot.clone(),
                        connection_generation: rec.generation,
                        subject_ref,
                        source_id: w.tool.clone(),
                        binding_id: format!("legacy:{owner}:{}:{}", c.name, w.tool),
                        selector_revision: rec.selector_revision,
                        adapter_kind: LEGACY_TOOL_WATCH_ADAPTER.into(),
                        advertised_predicates: Vec::new(),
                    });
                }
            }
        }
        sources
    }

    /// Build a [`ReplyConditionV1`] populated with live bound sources and
    /// real projected wait generations from `State::attention` (no generation-1 fallback).
    pub(crate) fn build_reply_condition_bound(&self, s: &State, item: &StagedItem, approval_revision: u64) -> Option<ReplyConditionV1> {
        let plan = item.plan.as_ref()?;
        if !plan.unless_reply {
            return None;
        }
        let dests: Vec<String> = item.provenance.iter().map(|p| p.destination.clone()).collect();
        let dest_digest = digest_hex(&dests.join(","));
        let payload_digest = item.hash.clone().unwrap_or_else(|| digest_hex(&item.input.to_string()));
        let tz = s.identity.zone(&item.person).name("UTC");
        let bound_sources = self.resolve_bound_sources(s, item);
        let linked_wait_generations: Vec<(String, u64)> = plan
            .work
            .as_deref()
            .map(|work_id| s.attention.active_waits_for_objective(work_id).into_iter().map(|w| (w.wait_id.clone(), w.generation)).collect())
            .unwrap_or_default();
        Some(ReplyConditionV1 {
            staged_id: item.id.clone(),
            approval_revision,
            owner: item.person.clone(),
            bound_sources,
            start_at: item.created_at,
            cutoff: if plan.before_dispatch { CutoffRule::BeforeDispatch } else { CutoffRule::FixedAt { at: plan.at } },
            time_zone: tz,
            thread: plan.thread.clone(),
            participants: dests,
            expected_direction: "inbound".into(),
            linked_wait_generations,
            payload_digest,
            destination_digest: dest_digest,
        })
    }

    /// Build a point-in-time [`ConditionSnapshot`] for [`evaluate`] from live `State`.
    pub(crate) fn build_condition_snapshot(&self, s: &State, item: &StagedItem, cond: &ReplyConditionV1) -> ConditionSnapshot {
        let plan = item.plan.as_ref();
        let deadline_at = item
            .condition_deadline
            .or_else(|| plan.and_then(|p| p.hold.as_ref().map(|h| h.deadline_at)))
            .or_else(|| plan.map(|p| conditional_deadline(p.at)))
            .unwrap_or_else(Utc::now);

        let positive_reply = if item.resolution == Some(Resolution::Replied) {
            Some(PositiveReply { source_ref: item.id.clone(), at: Utc::now() })
        } else {
            plan.and_then(|p| p.work.as_deref()).and_then(|work| {
                s.attention
                    .reply_links_for_objective(work)
                    .into_iter()
                    .filter(|d| d.eligible_at >= cond.start_at && (cond.bound_sources.is_empty() || cond.bound_sources.iter().any(|b| b.binding_id == d.binding_id)))
                    .min_by_key(|d| d.eligible_at)
                    .map(|d| PositiveReply { source_ref: d.source_id.clone(), at: d.eligible_at })
            })
        };

        let mut sources = Vec::with_capacity(cond.bound_sources.len());
        for bound in &cond.bound_sources {
            let conn = s.connections.get(&cond.owner, &bound.connector, &bound.slot);
            let feed = s.observation.get(&bound.binding_id);
            let connector_ok = self.connector_in(s, &bound.connector).is_some_and(|c| self.connected(&c, &cond.owner) && !self.lapsed(&c, &cond.owner));
            let halted = crate::halts::may_proceed(s, &crate::halts::Subject::person_app(&cond.owner, Some(&bound.connector)), crate::halts::Phase::Call).is_some();
            let (connection_active, connection_pending, connection_generation) = if bound.adapter_kind == LEGACY_TOOL_WATCH_ADAPTER {
                (connector_ok && !halted, false, conn.map(|r| r.generation))
            } else {
                (
                    conn.is_some_and(|r| r.lifecycle == ConnectionLifecycle::Active) && connector_ok && !halted,
                    conn.is_some_and(|r| r.lifecycle == ConnectionLifecycle::Pending),
                    conn.map(|r| r.generation),
                )
            };
            sources.push(SourceObservation {
                binding_id: bound.binding_id.clone(),
                connection_active,
                connection_pending,
                connection_generation,
                has_active_grant: connector_ok && !halted,
                active_gaps: feed.map(|f| f.gaps_affecting(cond.start_at)).unwrap_or_default(),
                last_read_start: feed.and_then(|f| f.last_read_start),
                last_read_finish: feed.and_then(|f| f.last_read_finish),
                cursor_ref: feed.and_then(|f| f.cursor_ref.clone()),
                matching_high_water_seq: feed.map_or(0, |f| f.matching_high_water_seq),
                latest_page_strict_ok: feed.is_some_and(|f| f.latest_page_strict_ok),
            });
        }

        let expired_authority = crate::halts::may_proceed(s, &crate::halts::Subject::person_app(&item.person, Some(&item.app)), crate::halts::Phase::Call).is_some();

        ConditionSnapshot { positive_reply, sources, deadline_at, expired_authority, matching_pending: false, remote_conditional_send_supported: false }
    }

    /// Evaluate and execute one due approved conditional send (`unless_reply == true`)
    /// through [`evaluate`], persisting `Replied`, `Held`, or a checked one-use
    /// `EffectReservation` + fenced `send_staged_authorized`.
    pub(crate) async fn execute_conditional_plan(self: &Arc<Self>, item: &StagedItem, by: &str, now: DateTime<Utc>) {
        let Some(plan) = item.plan.as_ref() else { return };
        let apps = self.reply_apps(&item.person, &item.app, plan.work.as_deref());
        let (cond, snap, deadline_at) = self.read(|s| {
            let cur = s.staged.get(&item.id).unwrap_or(item);
            let cond = cur.condition.clone().or_else(|| self.build_reply_condition_bound(s, cur, cur.revision));
            let deadline =
                cur.condition_deadline.or_else(|| cur.plan.as_ref().and_then(|p| p.hold.as_ref().map(|h| h.deadline_at))).unwrap_or_else(|| conditional_deadline(plan.at));
            let snap = cond.as_ref().map(|c| self.build_condition_snapshot(s, cur, c));
            (cond, snap, deadline)
        });

        let decision = match (cond.as_ref(), snap.as_ref()) {
            (Some(c), Some(sn)) => evaluate(c, sn, now),
            _ => ConditionDecision::Unknown { reason: UnknownReason::AmbiguousScope, retry_at: None },
        };

        match decision {
            ConditionDecision::Replied { .. } => {
                let id = item.id.clone();
                let res = self
                    .try_emit_all::<(), ()>(|s| {
                        let Some(cur) = s.staged.get(&id) else {
                            return CheckedPlan::Replay(());
                        };
                        if cur.resolution.is_some() {
                            return CheckedPlan::Replay(());
                        }
                        let mut evs = Vec::new();
                        if let Some(resv) = cur.reservation.as_ref().filter(|r| !r.cancelled && !r.consumed) {
                            evs.push((
                                "kernel".into(),
                                Ev::Staged(Change::ReservationCancelled {
                                    id: id.clone(),
                                    reservation_id: resv.reservation_id.clone(),
                                    reason: "qualifying_reply_received".into(),
                                    at: now,
                                }),
                            ));
                        }
                        evs.push(("kernel".into(), Ev::Staged(Change::Resolved { id: id.clone(), outcome: Resolution::Replied, by: "kernel".into(), grant_id: None })));
                        CheckedPlan::Emit(evs, ())
                    })
                    .await;
                if let Err(e) = res {
                    tracing::warn!("conditional plan {} replied resolution failed: {e:#}", item.id);
                }
            }
            ConditionDecision::Unknown { reason, retry_at } => {
                let hold_reason = if apps.is_empty() {
                    Some("missing_source")
                } else if now >= deadline_at || retry_at.is_none() || !reason.is_transient() {
                    Some(reason.as_str())
                } else {
                    None
                };
                if let Some(reason_str) = hold_reason {
                    let id = item.id.clone();
                    let reason_owned = reason_str.to_string();
                    tracing::warn!("planned conditional send {id} held ({reason_owned})");
                    let res = self
                        .try_emit_all::<(), ()>(|s| {
                            let eligible =
                                s.staged.get(&id).is_some_and(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.approved_by.is_some() && p.hold.is_none()));
                            if !eligible {
                                return CheckedPlan::Replay(());
                            }
                            CheckedPlan::Emit(vec![("kernel".into(), Ev::Staged(Change::Held { id: id.clone(), reason: reason_owned.clone(), held_at: now, deadline_at }))], ())
                        })
                        .await;
                    if let Err(e) = res {
                        tracing::warn!("planned conditional send {} hold not recorded: {e:#}", item.id);
                    }
                }
            }
            ConditionDecision::Satisfied(proofs) => {
                self.dispatch_satisfied_conditional(item, by, proofs, now).await;
            }
        }
    }

    /// Reserve and dispatch a conditional send whose bound sources proved strict
    /// negative coverage (`ConditionDecision::Satisfied`).
    async fn dispatch_satisfied_conditional(self: &Arc<Self>, item: &StagedItem, by: &str, proofs: Vec<CoverageProofV1>, now: DateTime<Utc>) {
        let Some(_claim) = Claim::take(&item.id) else { return };
        let id = item.id.clone();
        let expected_rev = item.revision;
        let expected_hash = item.hash.clone();
        let by_s = by.to_string();
        let reservation_id = new_id("resv");
        let operation_id = new_id("op");
        let resv_c = reservation_id.clone();
        let op_c = operation_id.clone();

        let reserved = self
            .try_emit_all::<(StagedItem, u64), &'static str>(|s| {
                let Some(cur) = s.staged.get(&id) else {
                    return CheckedPlan::Conflict("staged item missing");
                };
                if cur.resolution.is_some() || cur.revision != expected_rev || cur.hash != expected_hash {
                    return CheckedPlan::Conflict("staged item changed during conditional verification");
                }
                if cur.plan.as_ref().is_none_or(|p| p.approved_by.is_none() || p.hold.is_some()) {
                    return CheckedPlan::Conflict("conditional plan is not eligible");
                }
                if is_dispatch_unresolved(s, cur) {
                    return CheckedPlan::Conflict("prior dispatch attempt is unresolved");
                }
                let Some(cond) = &cur.condition else {
                    return CheckedPlan::Conflict("conditional plan missing bound condition");
                };
                for proof in &proofs {
                    let Some(src) = cond.bound_sources.iter().find(|b| b.binding_id == proof.binding_id) else {
                        return CheckedPlan::Conflict("proof references unbound source");
                    };
                    if !s.connections.is_active_generation(&cond.owner, &src.connector, &src.slot, src.connection_generation) {
                        return CheckedPlan::Conflict("bound connection generation changed");
                    }
                    let Some(feed) = s.observation.get(&proof.binding_id) else {
                        return CheckedPlan::Conflict("bound feed state missing");
                    };
                    if feed.cursor_ref.as_deref() != Some(proof.cursor_ref.as_str()) || !feed.gaps_affecting(cond.start_at).is_empty() || !feed.latest_page_strict_ok {
                        return CheckedPlan::Conflict("feed coverage changed before reservation commit");
                    }
                }
                let generation = cur.reservation.as_ref().map_or(1, |r| r.generation.saturating_add(1));
                let ev = Ev::Staged(Change::EffectReserved {
                    id: id.clone(),
                    reservation_id: resv_c.clone(),
                    operation_id: op_c.clone(),
                    generation,
                    approval_revision: cur.revision,
                    by: by_s.clone(),
                    reserved_at: now,
                    unconditional: false,
                    dispatch_at: None,
                    mandate_rule_id: None,
                });
                CheckedPlan::Emit(vec![("kernel".into(), ev)], (cur.clone(), generation))
            })
            .await;

        let (fresh_item, generation) = match reserved {
            Ok(WriteOutcome::Committed { receipt, .. }) => receipt,
            Ok(WriteOutcome::Replayed(_)) => return,
            Ok(WriteOutcome::Conflict(why)) => {
                tracing::debug!("conditional send {} reservation deferred: {why}", item.id);
                return;
            }
            Err(e) => {
                tracing::warn!("conditional send {} reservation failed: {e:#}", item.id);
                return;
            }
        };

        let binding = self.bind_staged_dispatch_account(&fresh_item, DispatchBinding::new(fresh_item.id.clone(), reservation_id.clone(), operation_id, generation));
        let outcome = match Box::pin(self.send_staged_authorized(&fresh_item, by, super::StagedAuth::ScopedReservation(binding))).await {
            Ok(Sent::Done) => Some(Resolution::Sent),
            Ok(Sent::Changed(_)) => Some(Resolution::Edited),
            Ok(Sent::NotDone(why)) => {
                tracing::warn!("conditional send {} did not complete: {why}", fresh_item.id);
                None
            }
            Err(e) => {
                tracing::warn!("conditional send {} failed: {e:#}", fresh_item.id);
                None
            }
        };
        if let Some(outcome) = outcome {
            let change = Change::Resolved { id: fresh_item.id.clone(), outcome, by: by.into(), grant_id: None };
            if let Err(e) = self.emit("kernel", Ev::Staged(change)).await {
                tracing::warn!("conditional send {} resolution not recorded: {e:#}", fresh_item.id);
            }
        } else {
            // Confirmed non-execution: cancel the unused reservation and hold visibly.
            // Uncertain execution (`is_dispatch_unresolved`) stays open for reconciliation.
            let sid = fresh_item.id.clone();
            let rid = reservation_id.clone();
            let deadline_at = fresh_item.condition_deadline.or_else(|| fresh_item.plan.as_ref().map(|p| conditional_deadline(p.at))).unwrap_or(now);
            let _ = self
                .try_emit_all::<(), ()>(|s| {
                    let Some(cur) = s.staged.get(&sid) else { return CheckedPlan::Replay(()) };
                    if cur.resolution.is_some() || is_dispatch_unresolved(s, cur) {
                        return CheckedPlan::Replay(());
                    }
                    let mut evs = Vec::new();
                    if cur.reservation.as_ref().is_some_and(|r| r.reservation_id == rid && !r.cancelled) {
                        evs.push((
                            "kernel".into(),
                            Ev::Staged(Change::ReservationCancelled { id: sid.clone(), reservation_id: rid.clone(), reason: "dispatch_not_executed".into(), at: Utc::now() }),
                        ));
                    }
                    if cur.plan.as_ref().is_some_and(|p| p.hold.is_none()) {
                        evs.push(("kernel".into(), Ev::Staged(Change::Held { id: sid.clone(), reason: "dispatch_failed".into(), held_at: Utc::now(), deadline_at })));
                    }
                    if evs.is_empty() {
                        CheckedPlan::Replay(())
                    } else {
                        CheckedPlan::Emit(evs, ())
                    }
                })
                .await;
        }
    }
}
