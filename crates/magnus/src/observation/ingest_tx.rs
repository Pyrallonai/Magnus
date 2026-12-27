//! Single-transaction checked ingestion for native observations and watch reads
//! (Revision 2 §1.2, §2.1).
//!
//! Ensures that every source advance (`FeedAdvancedV1`), positive conditional
//! send cancellation (`ReservationCancelled` + `Resolution::Replied`), durable
//! `DeliveryBatchV1` links, and seen-cursor advance (`WatchedSeen`) commit
//! atomically under one `try_emit_all` lock, and that first-read (`seed`)
//! baselines still evaluate qualifying replies against waiting work and
//! conditional plans without flooding historical ambient notifications.

use super::binding::FeedKey;
use super::protocol::{cursor_ref, ObservationPageV1};
use super::sync::{CommitReceipt, SyncConflict};
use crate::commit::WriteOutcome;
use crate::events::{Ev, FeedAdvancedPayload, WatchedSeenPayload};
use crate::kernel::{CheckedPlan, Kernel};
use crate::staging::{Change as StagedChange, Resolution};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn parse_rfc3339_or(s: &str, fallback: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)).unwrap_or(fallback)
}

/// Normalize inbound non-draft non-removed changes of an [`ObservationPageV1`]
/// into `(source_id, item_json)` pairs suitable for structured reply matching.
pub(crate) fn inbound_page_news(page: &ObservationPageV1) -> Vec<(String, Value)> {
    page.changes
        .iter()
        .filter(|ch| ch.change_kind != "removed" && !ch.is_draft && ch.direction == "inbound")
        .map(|ch| {
            let val = json!({
                "message_id": ch.object_id,
                "thread_id": ch.thread_id.clone().unwrap_or_else(|| ch.object_id.clone()),
                "conversation_id": ch.thread_id.clone().unwrap_or_else(|| ch.object_id.clone()),
                "from": ch.from.clone().unwrap_or_default(),
                "subject": ch.subject.clone().unwrap_or_default(),
                "snippet": ch.snippet.clone().unwrap_or_default(),
                "revision": ch.revision,
            });
            (ch.object_id.clone(), val)
        })
        .collect()
}

/// Append conditional plan cancellations and durable delivery batch events
/// against live `state` inside a `try_emit_all` closure.
#[allow(clippy::too_many_arguments)]
fn append_match_and_delivery_events(
    state: &crate::state::State,
    person: &str,
    app: &str,
    binding_id: &str,
    news: &[(String, Value)],
    precomputed_replies: &[(String, String)],
    include_ambient: bool,
    before: DateTime<Utc>,
    now: DateTime<Utc>,
    evs: &mut Vec<(String, Ev)>,
) {
    let mut replies: Vec<(String, String)> = precomputed_replies
        .iter()
        .filter(|(work, _)| {
            state.open_work.get(work).map_or_else(
                || !state.attention.active_waits_for_objective(work).is_empty(),
                |i| i.status.open() && !i.paused && !i.woken.contains(&crate::open_work::Why::Replied),
            )
        })
        .cloned()
        .collect();

    let hits = state.staged.matching_plan_hits(person, app, news, &replies, before);
    for (staged_id, work_opt, fresh_id) in hits {
        if let Some(cur) = state.staged.get(&staged_id).filter(|c| c.resolution.is_none()) {
            if let Some(resv) = cur.reservation.as_ref().filter(|r| !r.cancelled && !r.consumed) {
                evs.push((
                    "kernel".into(),
                    Ev::Staged(StagedChange::ReservationCancelled {
                        id: staged_id.clone(),
                        reservation_id: resv.reservation_id.clone(),
                        reason: "qualifying_reply_received".into(),
                        at: now,
                    }),
                ));
            }
            evs.push(("kernel".into(), Ev::Staged(StagedChange::Resolved { id: staged_id, outcome: Resolution::Replied, by: "kernel".into(), grant_id: None })));
            if let Some(work) = work_opt {
                let open = state.open_work.get(&work).is_some_and(|i| i.status.open() && !i.woken.contains(&crate::open_work::Why::Replied));
                if open && !replies.iter().any(|(r, src)| r == &work && src == &fresh_id) {
                    replies.push((work, fresh_id));
                }
            }
        }
    }

    let rest: Vec<&(String, Value)> = if include_ambient { news.iter().filter(|(id, _)| !replies.iter().any(|(_, r)| r == id)).collect() } else { Vec::new() };
    let fresh_ids: Vec<&String> = if include_ambient { news.iter().map(|(id, _)| id).collect() } else { replies.iter().map(|(_, src)| src).collect() };
    if let Some(batch) = crate::attention::ingest::build_watch_batch_for(person, binding_id, &replies, news, &rest, &fresh_ids, Some(state)) {
        evs.push(("kernel".into(), Ev::Attention(batch)));
    }
}

impl Kernel {
    /// Atomically commit one native observation page (`FeedAdvancedV1`) together
    /// with every qualifying conditional send cancellation, durable
    /// `DeliveryBatchV1`, and (when `page.complete`) watch seen-cursor update in
    /// ONE `try_emit_all` transaction (Revision 2 §1.2, §2.1).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_observation_advance(
        &self,
        key: &FeedKey,
        expected_cursor_ref: Option<String>,
        round_id: &str,
        page: &ObservationPageV1,
        person: &str,
        remote_tool: &str,
        is_seed: bool,
        seen_ids_if_complete: Option<Vec<String>>,
        precomputed_replies: &[(String, String)],
        page_news: &[(String, Value)],
        before: DateTime<Utc>,
        actor: &str,
    ) -> Result<std::result::Result<CommitReceipt, SyncConflict>> {
        let binding_id = key.binding_id();
        let key_c = key.clone();
        let expected_c = expected_cursor_ref.clone();
        let round_s = round_id.to_string();
        let page_c = page.clone();
        let person_s = person.to_string();
        let remote_s = remote_tool.to_string();
        let actor_s = actor.to_string();
        let replies_c = precomputed_replies.to_vec();
        let news_c = page_news.to_vec();
        let now = Utc::now();

        let out = self
            .try_emit_all::<CommitReceipt, SyncConflict>(move |state| {
                if !state.connections.is_active_generation(&key_c.owner, &key_c.connector, &key_c.slot, key_c.connection_generation) {
                    let cur = state.connections.get(&key_c.owner, &key_c.connector, &key_c.slot).map(|r| r.generation);
                    return CheckedPlan::Conflict(SyncConflict::StaleGeneration { expected: key_c.connection_generation, current: cur });
                }
                let existing = state.observation.get(&binding_id);
                let cur_cursor = existing.and_then(|f| f.cursor_ref.clone());
                if cur_cursor != expected_c {
                    return CheckedPlan::Conflict(SyncConflict::CursorMismatch { expected: expected_c.clone(), current: cur_cursor });
                }
                let mut fresh_changes: Vec<Value> = Vec::new();
                let mut fresh_ids: BTreeSet<String> = BTreeSet::new();
                let mut batch_seen: BTreeSet<(String, String)> = BTreeSet::new();
                for ch in &page_c.changes {
                    let pair = (ch.object_id.clone(), ch.revision.clone());
                    let already = existing.is_some_and(|f| f.seen_revisions.contains(&pair)) || !batch_seen.insert(pair);
                    if !already {
                        fresh_ids.insert(ch.object_id.clone());
                        fresh_changes.push(ch.to_value());
                    }
                }
                let gaps: Vec<String> = page_c.gaps.iter().map(|g| g.kind.clone()).collect();
                let resulting_cursor_ref = if page_c.complete { page_c.terminal_cursor_ref.as_deref().map(cursor_ref).or(cur_cursor.clone()) } else { cur_cursor.clone() };
                let cursor_secret = if page_c.complete { page_c.terminal_cursor_ref.clone() } else { None };
                let continuation_ref = if page_c.complete { None } else { page_c.continuation_ref.clone() };
                let receipt = CommitReceipt {
                    binding_id: binding_id.clone(),
                    resulting_cursor_ref: resulting_cursor_ref.clone(),
                    new_changes: fresh_changes.len() as u64,
                    gaps_recorded: gaps.clone(),
                };
                let mut evs = vec![(
                    actor_s.clone(),
                    Ev::FeedAdvanced(FeedAdvancedPayload {
                        v: 1,
                        owner: key_c.owner.clone(),
                        connector: key_c.connector.clone(),
                        slot: key_c.slot.clone(),
                        source_id: key_c.source_id.clone(),
                        binding_id: binding_id.clone(),
                        connection_generation: key_c.connection_generation,
                        definition_revision: key_c.definition_revision.clone(),
                        expected_cursor_ref: expected_c.clone(),
                        resulting_cursor_ref,
                        round_id: round_s.clone(),
                        observed_start: parse_rfc3339_or(&page_c.observed_start, now),
                        observed_finish: parse_rfc3339_or(&page_c.observed_finish, now),
                        complete: page_c.complete,
                        gaps,
                        change_count: fresh_changes.len() as u64,
                        provider_sequence: page_c.provider_sequence.clone(),
                        strict_absence_ok: Some(super::coverage::page_satisfies_strict_absence(&page_c)),
                        completeness_basis: Some(page_c.completeness_basis.clone()),
                        cursor_secret,
                        continuation_ref,
                        changes: fresh_changes,
                    }),
                )];

                // Evaluate positive matches on EVERY page (including seed and incomplete pages),
                // and persist ambient items on every incremental non-seed page so multi-page
                // incremental syncs never drop items from non-terminal pages.
                let fresh_news: Vec<(String, Value)> = news_c.iter().filter(|(id, _)| fresh_ids.contains(id)).cloned().collect();
                if !fresh_news.is_empty() {
                    let fresh_replies: Vec<(String, String)> = replies_c.iter().filter(|(_, src)| fresh_ids.contains(src)).cloned().collect();
                    let include_ambient = !is_seed;
                    append_match_and_delivery_events(state, &person_s, &key_c.connector, &binding_id, &fresh_news, &fresh_replies, include_ambient, before, now, &mut evs);
                }

                if page_c.complete {
                    if let Some(ids) = seen_ids_if_complete.clone() {
                        evs.push((
                            format!("person:{person_s}"),
                            Ev::WatchedSeen(WatchedSeenPayload { person: person_s.clone(), app: key_c.connector.clone(), tool: remote_s.clone(), ids, full: true }),
                        ));
                    }
                }
                CheckedPlan::Emit(evs, receipt)
            })
            .await?;

        match out {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(Ok(receipt)),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Atomically commit legacy watch-read matches, conditional send
    /// cancellations, durable delivery batch, and seen-window advance in ONE
    /// `try_emit_all` transaction. Evaluates baseline replies even when
    /// `is_seed == true`, while keeping historical items out of ambient wakes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_watch_matches_atomic(
        &self,
        person: &str,
        app: &str,
        remote: &str,
        ids: Vec<String>,
        news: &[(String, Value)],
        precomputed_replies: &[(String, String)],
        is_seed: bool,
        before: DateTime<Utc>,
    ) -> Result<()> {
        let person_s = person.to_string();
        let app_s = app.to_string();
        let remote_s = remote.to_string();
        let binding_id = format!("legacy:{person}:{app}:{remote}");
        let news_c = news.to_vec();
        let replies_c = precomputed_replies.to_vec();
        let now = Utc::now();

        let _ = self
            .try_emit_all::<(), ()>(move |state| {
                let mut evs = Vec::new();
                if !news_c.is_empty() {
                    append_match_and_delivery_events(state, &person_s, &app_s, &binding_id, &news_c, &replies_c, !is_seed, before, now, &mut evs);
                }
                evs.push((
                    format!("person:{person_s}"),
                    Ev::WatchedSeen(WatchedSeenPayload { person: person_s.clone(), app: app_s.clone(), tool: remote_s.clone(), ids: ids.clone(), full: true }),
                ));
                CheckedPlan::Emit(evs, ())
            })
            .await?;
        Ok(())
    }
}
