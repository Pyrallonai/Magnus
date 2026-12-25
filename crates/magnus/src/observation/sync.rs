//! Observation feed ledger projection, checked `FeedAdvancedV1` commits,
//! and kernel-driven native synchronization (`poll_native_watch`).

use super::binding::FeedKey;
use super::protocol::{cursor_ref, ObservationPageV1, ObserveV1, PROTOCOL_V1};
use crate::commit::WriteOutcome;
use crate::config::Watch;
use crate::events::{Ev, FeedAdvancedPayload};
use crate::forget::{Erased, Forget};
use crate::kernel::{CheckedPlan, Kernel};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Maximum continuation pages fetched in a single native sync round.
pub const MAX_OBSERVE_PAGES_PER_ROUND: usize = 64;

/// Maximum deduplicated `(object_id, revision)` keys kept in memory per binding.
const MAX_SEEN_REVISIONS_PER_BINDING: usize = 4096;

/// Projected state of one observation binding from `FeedAdvancedV1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedState {
    pub owner: String,
    pub connector: String,
    pub slot: String,
    pub source_id: String,
    pub connection_generation: u64,
    pub definition_revision: String,
    pub cursor_ref: Option<String>,
    pub cursor_secret: Option<String>,
    /// Unresolved gaps accumulated on this binding (preserved across cursor resets).
    pub active_gaps: Vec<String>,
    pub last_complete_at: Option<DateTime<Utc>>,
    pub last_read_start: Option<DateTime<Utc>>,
    pub last_read_finish: Option<DateTime<Utc>>,
    pub latest_page_strict_ok: bool,
    pub matching_high_water_seq: i64,
    pub last_round_id: Option<String>,
    pub total_changes_committed: u64,
    pub seen_revisions: BTreeSet<(String, String)>,
}

/// Projection of `FeedAdvancedV1` events keyed by canonical `binding_id`.
#[derive(Default, Debug)]
pub struct Ledger {
    feeds: BTreeMap<String, FeedState>,
}

impl Ledger {
    pub fn apply(&mut self, p: &FeedAdvancedPayload, _at: DateTime<Utc>, seq: i64) {
        let entry = self.feeds.entry(p.binding_id.clone()).or_insert_with(|| FeedState {
            owner: p.owner.clone(),
            connector: p.connector.clone(),
            slot: p.slot.clone(),
            source_id: p.source_id.clone(),
            connection_generation: p.connection_generation,
            definition_revision: p.definition_revision.clone(),
            cursor_ref: None,
            cursor_secret: None,
            active_gaps: Vec::new(),
            last_complete_at: None,
            last_read_start: None,
            last_read_finish: None,
            latest_page_strict_ok: false,
            matching_high_water_seq: 0,
            last_round_id: None,
            total_changes_committed: 0,
            seen_revisions: BTreeSet::new(),
        });
        entry.connection_generation = p.connection_generation;
        entry.definition_revision = p.definition_revision.clone();
        entry.last_round_id = Some(p.round_id.clone());
        entry.last_read_start = Some(p.observed_start);
        entry.last_read_finish = Some(p.observed_finish);
        entry.latest_page_strict_ok = p.complete && p.gaps.is_empty();
        entry.matching_high_water_seq = entry.matching_high_water_seq.max(seq);
        // Preserve gaps across cursor resets; deduplicate gap labels.
        for g in &p.gaps {
            if !entry.active_gaps.contains(g) {
                entry.active_gaps.push(g.clone());
            }
        }
        if p.complete {
            if let Some(ref cur) = p.resulting_cursor_ref {
                entry.cursor_ref = Some(cur.clone());
            }
            if let Some(ref secret) = p.cursor_secret {
                entry.cursor_secret = Some(secret.clone());
            }
            entry.last_complete_at = Some(p.observed_finish);
        }
        entry.total_changes_committed = entry.total_changes_committed.saturating_add(p.change_count);
        for c in &p.changes {
            if let (Some(id), Some(rev)) = (c["object_id"].as_str(), c["revision"].as_str()) {
                if entry.seen_revisions.len() >= MAX_SEEN_REVISIONS_PER_BINDING {
                    if let Some(first) = entry.seen_revisions.iter().next().cloned() {
                        entry.seen_revisions.remove(&first);
                    }
                }
                entry.seen_revisions.insert((id.to_string(), rev.to_string()));
            }
        }
    }

    pub fn get(&self, binding_id: &str) -> Option<&FeedState> {
        self.feeds.get(binding_id)
    }

    /// Whether `(object_id, revision)` was already committed on this binding.
    pub fn has_seen_revision(&self, binding_id: &str, object_id: &str, revision: &str) -> bool {
        self.feeds.get(binding_id).is_some_and(|f| f.seen_revisions.contains(&(object_id.to_string(), revision.to_string())))
    }
}

impl Forget for Ledger {
    fn forget(&mut self, who: &Erased) {
        self.feeds.retain(|_, f| !who.is(&f.owner));
    }
}

/// Typed conflict returned when committing an observation page fails preconditions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncConflict {
    /// Connection slot is no longer Active at the binding's generation.
    StaleGeneration { expected: u64, current: Option<u64> },
    /// Another round advanced the binding's cursor between read and commit.
    CursorMismatch { expected: Option<String>, current: Option<String> },
}

/// Receipt returned when a checked `FeedAdvancedV1` write commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    pub binding_id: String,
    pub resulting_cursor_ref: Option<String>,
    pub new_changes: u64,
    pub gaps_recorded: Vec<String>,
}

fn parse_rfc3339_or(s: &str, fallback: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)).unwrap_or(fallback)
}

impl Kernel {
    /// Atomically commit one validated [`ObservationPageV1`] via `try_emit_all`:
    /// - verifies the connection slot is STILL `Active` at `key.connection_generation`,
    /// - verifies `expected_cursor_ref` matches the current projected checkpoint,
    /// - deduplicates changes by `(object_id, revision)`,
    /// - preserves prior gaps across resets, and
    /// - advances the checkpoint cursor ONLY when `page.complete` is true.
    pub async fn commit_observation_page(
        &self,
        key: &FeedKey,
        expected_cursor_ref: Option<String>,
        round_id: &str,
        page: &ObservationPageV1,
        actor: &str,
    ) -> Result<std::result::Result<CommitReceipt, SyncConflict>> {
        let binding_id = key.binding_id();
        let key_c = key.clone();
        let expected_c = expected_cursor_ref.clone();
        let round_s = round_id.to_string();
        let page_c = page.clone();
        let actor_s = actor.to_string();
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
                let mut batch_seen: BTreeSet<(String, String)> = BTreeSet::new();
                for ch in &page_c.changes {
                    let pair = (ch.object_id.clone(), ch.revision.clone());
                    let already = existing.is_some_and(|f| f.seen_revisions.contains(&pair)) || !batch_seen.insert(pair);
                    if !already {
                        fresh_changes.push(ch.to_value());
                    }
                }
                let gaps: Vec<String> = page_c.gaps.iter().map(|g| g.kind.clone()).collect();
                let resulting_cursor_ref = if page_c.complete { page_c.terminal_cursor_ref.as_deref().map(cursor_ref).or(cur_cursor.clone()) } else { cur_cursor.clone() };
                let cursor_secret = if page_c.complete { page_c.terminal_cursor_ref.clone() } else { None };
                let receipt = CommitReceipt {
                    binding_id: binding_id.clone(),
                    resulting_cursor_ref: resulting_cursor_ref.clone(),
                    new_changes: fresh_changes.len() as u64,
                    gaps_recorded: gaps.clone(),
                };
                let ev = Ev::FeedAdvanced(FeedAdvancedPayload {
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
                    cursor_secret,
                    changes: fresh_changes,
                });
                CheckedPlan::Emit(vec![(actor_s.clone(), ev)], receipt)
            })
            .await?;

        match out {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(Ok(receipt)),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Execute one kernel-driven native observation round for a `Watch` that
    /// carries an [`crate::config::ObservationDescriptor`]. Never dispatches a
    /// duplicate legacy tool poll when native observation owns the feed.
    pub(crate) async fn poll_native_watch(self: &Arc<Self>, person: &str, app: &str, w: &Watch, now: DateTime<Utc>) -> Result<(), String> {
        let Some(desc) = w.observation.as_ref() else {
            return Err("watch has no native observation descriptor".into());
        };
        let c = self.connector(app).ok_or("the app is no longer offered")?;
        let p = self.person(person).ok_or("no such person")?;
        if !crate::policy::may_use_app(&p, &c) {
            return Err("the person may not use the app".into());
        }
        if let Some(h) = self.hold(&crate::halts::Subject::person_app(person, Some(app)), crate::halts::Phase::Call) {
            return Err(h.said());
        }
        let account = self.watch_account(&c, person).ok_or("the person is not connected to the app")?;
        let slot = account.slot_name().to_string();
        let owner = account.owner.key();
        let conn = self.read(|s| s.connections.get(&owner, app, &slot).cloned()).ok_or("connection generation not initialized")?;
        if conn.lifecycle != crate::events::ConnectionLifecycle::Active {
            return Err("connection is pending or disconnected".into());
        }
        let subject_ref = conn.subject_ref.clone().ok_or("connection has no subject_ref")?;
        let key = FeedKey::from_descriptor(&owner, app, &slot, conn.generation, &subject_ref, desc);
        let binding_id = key.binding_id();
        let (expected_cursor_ref, expected_cursor_secret) =
            self.read(|s| s.observation.get(&binding_id).map(|f| (f.cursor_ref.clone(), f.cursor_secret.clone())).unwrap_or((None, None)));

        let secret = self.connector_secret(&c, &account).await.map_err(|e| format!("{e:#}"))?.ok_or("no active credential")?;
        let host = self.connection_store(app, &account);
        let stop_gen = self.brokered.generation(app, &account);
        let k_ref = self.clone();
        let app_s = app.to_string();
        let owner_s = owner.clone();
        let slot_s = slot.clone();
        let conn_gen = conn.generation;
        let acct_c = account.clone();
        let fence = move || -> std::result::Result<(), String> {
            if k_ref.brokered.generation(&app_s, &acct_c) != stop_gen {
                return Err("brokered instance stopped during observation".into());
            }
            if !k_ref.read(|s| s.connections.is_active_generation(&owner_s, &app_s, &slot_s, conn_gen)) {
                return Err("connection generation changed during observation".into());
            }
            Ok(())
        };

        let round_id = crate::kernel::new_id("obs");
        let mode = if expected_cursor_secret.is_some() { "incremental" } else { "seed" };
        let mut page_ref: Option<String> = None;
        let mut expected_cur = expected_cursor_ref;
        let mut collected_items: Vec<Value> = Vec::new();
        let mut saw_complete = false;

        for _ in 0..MAX_OBSERVE_PAGES_PER_ROUND {
            let req = ObserveV1 {
                protocol_version: PROTOCOL_V1.into(),
                adapter_kind: desc.adapter_kind.clone(),
                mode: mode.into(),
                source_id: desc.source_id.clone(),
                feed_ref: binding_id.clone(),
                connection_generation: conn.generation,
                definition_revision: key.definition_revision.clone(),
                resource_selector: desc.resource_selector.clone(),
                expected_checkpoint: expected_cursor_secret.clone(),
                page_ref: page_ref.clone(),
                target_interval: None,
                verification_ref: None,
            };
            let page = self.brokered.observe(&c, &account, Some(secret.expose()), host.as_deref(), &req, &fence).await.map_err(|e| format!("{e:?}"))?;
            let receipt = self
                .commit_observation_page(&key, expected_cur.clone(), &round_id, &page, "kernel")
                .await
                .map_err(|e| format!("{e:#}"))?
                .map_err(|conflict| format!("observation commit conflict: {conflict:?}"))?;
            expected_cur = receipt.resulting_cursor_ref;
            for ch in &page.changes {
                if ch.change_kind != "removed" && !ch.is_draft && ch.direction == "inbound" {
                    collected_items.push(json!({
                        "message_id": ch.object_id,
                        "thread_id": ch.thread_id.clone().unwrap_or_else(|| ch.object_id.clone()),
                        "conversation_id": ch.thread_id.clone().unwrap_or_else(|| ch.object_id.clone()),
                        "from": ch.from.clone().unwrap_or_default(),
                        "subject": ch.subject.clone().unwrap_or_default(),
                        "snippet": ch.snippet.clone().unwrap_or_default(),
                        "revision": ch.revision,
                    }));
                }
            }
            if page.complete || page.continuation_ref.is_none() {
                saw_complete = page.complete;
                break;
            }
            page_ref = page.continuation_ref;
        }

        let synthetic = if w.items == "/threads" { json!({ "threads": collected_items }) } else { json!({ "messages": collected_items }) };
        if saw_complete {
            // Complete round: bridge normalized inbound changes through full durable delivery and mark answered.
            if self.note_watched(person, app, &w.tool, &c.watch, &synthetic).await {
                self.answered_polls.note(person, app, &w.tool, now);
            }
        } else if !collected_items.is_empty() {
            // Incomplete round or page gap (Revision 2 §1.2): apply positive matches
            // immediately so qualifying replies cancel conditional sends and persist
            // durable links without advancing `answered_polls` or seen watermarks.
            self.apply_incomplete_positive_matches(person, app, &binding_id, w, &synthetic, now).await;
        }
        Ok(())
    }

    /// Apply positive open-work and conditional-plan matches from an incomplete
    /// observation round without advancing complete-poll watermarks (Revision 2 §1.2).
    pub(crate) async fn apply_incomplete_positive_matches(self: &Arc<Self>, person: &str, app: &str, binding_id: &str, w: &Watch, data: &Value, now: DateTime<Utc>) {
        let Some(mut ids) = crate::watch_reads::ids(data, &w.items, &w.id) else { return };
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return;
        }
        let fresh: Vec<&String> = ids.iter().collect();
        let news = crate::open_work::news(w, data, &fresh);
        let before = self.read(|s| s.watch.last_polled(person, app, &w.tool)).or(Some(now));
        let replies = match Box::pin(self.open_work_replies(person, app, &news, before)).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("incomplete observation match for {person}/{app} failed: {e:#}");
                return;
            }
        };
        let stopped = match Box::pin(self.plans_replied(person, app, &news, &replies, before)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("incomplete observation plan cancel for {person}/{app} failed: {e:#}");
                Vec::new()
            }
        };
        let mut combined = replies;
        for (work, src) in stopped {
            let open = self.read(|s| s.open_work.get(&work).is_some_and(|i| i.status.open() && !i.woken.contains(&crate::open_work::Why::Replied)));
            if open && !combined.iter().any(|(w_id, s_id)| w_id == &work && s_id == &src) {
                combined.push((work, src));
            }
        }
        if combined.is_empty() {
            return;
        }
        if let Some(mut batch) = crate::attention::ingest::build_watch_batch(person, app, &w.tool, &combined, &[], &fresh) {
            if let crate::attention::Change::DeliveryBatch { binding_id: ref mut bid, .. } = batch {
                *bid = binding_id.to_string();
            }
            if let Err(e) = self.emit("kernel", Ev::Attention(batch)).await {
                tracing::warn!("incomplete observation durable batch failed for {person}/{app}: {e:#}");
            }
        }
    }
}
