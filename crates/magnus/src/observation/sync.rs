//! Observation feed ledger projection, checked `FeedAdvancedV1` commits,
//! and kernel-driven native synchronization (`poll_native_watch`).

use super::binding::FeedKey;
#[cfg(test)]
use super::protocol::ObservationPageV1;
use super::protocol::{ObserveV1, PROTOCOL_V1};
use crate::config::Watch;
use crate::events::FeedAdvancedPayload;
use crate::forget::{Erased, Forget};
use crate::kernel::Kernel;
#[cfg(test)]
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
    /// Event seq that stored `cursor_secret` in owner-scoped content (for recall after restart).
    pub cursor_seq: Option<i64>,
    /// Persisted resumable pagination token for multi-slice syncs (>64 pages or restart mid-sync).
    pub continuation_ref: Option<String>,
    /// Event seq that stored `continuation_ref` in owner-scoped content (for recall after restart).
    pub continuation_seq: Option<i64>,
    /// Unresolved gaps accumulated on this binding (preserved across cursor resets).
    pub active_gaps: Vec<String>,
    /// Timestamp of the most recent recorded gap on this binding.
    pub last_gap_at: Option<DateTime<Utc>>,
    /// Timestamp of the first complete, gap-free strict page after any prior gap.
    pub clean_since: Option<DateTime<Utc>>,
    pub last_complete_at: Option<DateTime<Utc>>,
    pub last_read_start: Option<DateTime<Utc>>,
    pub last_read_finish: Option<DateTime<Utc>>,
    pub latest_page_strict_ok: bool,
    pub matching_high_water_seq: i64,
    pub last_round_id: Option<String>,
    pub total_changes_committed: u64,
    pub seen_revisions: BTreeSet<(String, String)>,
    seen_order: VecDeque<(String, String)>,
}

impl FeedState {
    /// Gaps overlapping a condition starting at `start_at`. A historical gap
    /// followed by a complete, gap-free strict resync at or before `start_at`
    /// does not affect intervals strictly after that clean baseline.
    pub fn gaps_affecting(&self, start_at: DateTime<Utc>) -> Vec<String> {
        if let Some(clean) = self.clean_since {
            if clean <= start_at && self.last_gap_at.is_none_or(|g| g < clean) {
                return Vec::new();
            }
        }
        self.active_gaps.clone()
    }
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
            cursor_seq: None,
            continuation_ref: None,
            continuation_seq: None,
            active_gaps: Vec::new(),
            last_gap_at: None,
            clean_since: None,
            last_complete_at: None,
            last_read_start: None,
            last_read_finish: None,
            latest_page_strict_ok: false,
            matching_high_water_seq: 0,
            last_round_id: None,
            total_changes_committed: 0,
            seen_revisions: BTreeSet::new(),
            seen_order: VecDeque::new(),
        });
        entry.connection_generation = p.connection_generation;
        entry.definition_revision = p.definition_revision.clone();
        entry.last_round_id = Some(p.round_id.clone());
        entry.last_read_start = Some(p.observed_start);
        entry.last_read_finish = Some(p.observed_finish);
        let strict_ok = p.strict_absence_ok.unwrap_or(p.complete && p.gaps.is_empty());
        entry.latest_page_strict_ok = strict_ok;
        entry.matching_high_water_seq = entry.matching_high_water_seq.max(seq);
        // Preserve gaps across cursor resets; deduplicate gap labels.
        if !p.gaps.is_empty() {
            entry.last_gap_at = Some(p.observed_finish);
            entry.clean_since = None;
            for g in &p.gaps {
                if !entry.active_gaps.contains(g) {
                    entry.active_gaps.push(g.clone());
                }
            }
        } else if p.complete && strict_ok && entry.clean_since.is_none() {
            entry.clean_since = Some(p.observed_start);
        }
        if p.complete {
            if let Some(ref cur) = p.resulting_cursor_ref {
                entry.cursor_ref = Some(cur.clone());
                entry.cursor_seq = Some(seq);
            }
            if let Some(ref secret) = p.cursor_secret {
                entry.cursor_secret = Some(secret.clone());
            }
            entry.continuation_ref = None;
            entry.continuation_seq = None;
            entry.last_complete_at = Some(p.observed_finish);
        } else {
            entry.continuation_ref = p.continuation_ref.clone();
            entry.continuation_seq = Some(seq);
        }
        entry.total_changes_committed = entry.total_changes_committed.saturating_add(p.change_count);
        for c in &p.changes {
            if let (Some(id), Some(rev)) = (c["object_id"].as_str(), c["revision"].as_str()) {
                let pair = (id.to_string(), rev.to_string());
                if entry.seen_revisions.insert(pair.clone()) {
                    entry.seen_order.push_back(pair);
                    while entry.seen_order.len() > MAX_SEEN_REVISIONS_PER_BINDING {
                        if let Some(oldest) = entry.seen_order.pop_front() {
                            entry.seen_revisions.remove(&oldest);
                        }
                    }
                }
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

impl Kernel {
    #[cfg(test)]
    pub(crate) async fn commit_observation_page(
        &self,
        key: &FeedKey,
        expected_cursor_ref: Option<String>,
        round_id: &str,
        page: &ObservationPageV1,
        actor: &str,
    ) -> Result<std::result::Result<CommitReceipt, SyncConflict>> {
        self.commit_observation_advance(key, expected_cursor_ref, round_id, page, &key.owner, "list_messages", true, None, &[], &[], Utc::now(), actor).await
    }

    /// Recall `(cursor_ref, cursor_secret, continuation_ref)` from a projected
    /// [`FeedState`], falling back to owner-scoped `public.content` whenever
    /// `cursor_secret` or `continuation_ref` was stripped across a restart.
    pub(crate) async fn recall_feed_tokens_for(&self, owner: &str, f: &FeedState) -> (Option<String>, Option<String>, Option<String>) {
        let cursor_ref = f.cursor_ref.clone();
        let mut cursor_secret = f.cursor_secret.clone();
        let mut continuation_ref = f.continuation_ref.clone();
        if !owner.starts_with("workspace:") {
            let mut seqs = Vec::new();
            if cursor_secret.is_none() && cursor_ref.is_some() {
                if let Some(seq) = f.cursor_seq {
                    seqs.push(seq);
                }
            }
            if continuation_ref.is_none() {
                if let Some(seq) = f.continuation_seq {
                    if !seqs.contains(&seq) {
                        seqs.push(seq);
                    }
                }
            }
            if !seqs.is_empty() {
                if let Ok(content) = self.recall.content(owner, &seqs).await {
                    if cursor_secret.is_none() {
                        if let Some(seq) = f.cursor_seq {
                            cursor_secret = content.get(&seq).and_then(|c| c["cursor_secret"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                        }
                    }
                    if continuation_ref.is_none() {
                        if let Some(seq) = f.continuation_seq {
                            continuation_ref = content.get(&seq).and_then(|c| c["continuation_ref"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                        }
                    }
                }
            }
        }
        (cursor_ref, cursor_secret, continuation_ref)
    }

    /// Load `(cursor_ref, cursor_secret, continuation_ref)` for a feed binding,
    /// recalling `cursor_secret` and `continuation_ref` from owner-scoped
    /// erasable content when stripped across a process restart.
    pub(crate) async fn recall_feed_tokens(&self, owner: &str, binding_id: &str) -> (Option<String>, Option<String>, Option<String>) {
        let Some(f) = self.read(|s| s.observation.get(binding_id).cloned()) else {
            return (None, None, None);
        };
        self.recall_feed_tokens_for(owner, &f).await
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
        let (expected_cursor_ref, expected_cursor_secret, persisted_continuation) = self.recall_feed_tokens(&owner, &binding_id).await;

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
        let is_seed = expected_cursor_secret.is_none();
        let mode = if is_seed { "seed" } else { "incremental" };
        let mut page_ref: Option<String> = persisted_continuation;
        let mut expected_cur = expected_cursor_ref;
        let mut seen_ids: Vec<String> = Vec::new();
        let before = now;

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
            let page_news = super::ingest_tx::inbound_page_news(&page);
            for (id, _) in &page_news {
                if !seen_ids.contains(id) {
                    seen_ids.push(id.clone());
                }
            }
            let replies =
                if page_news.is_empty() { Vec::new() } else { Box::pin(self.open_work_replies(person, app, &page_news, Some(before))).await.map_err(|e| format!("{e:#}"))? };
            let seen_opt = if page.complete {
                let mut sorted = seen_ids.clone();
                sorted.sort();
                sorted.dedup();
                Some(sorted)
            } else {
                None
            };
            let receipt = self
                .commit_observation_advance(&key, expected_cur.clone(), &round_id, &page, person, &w.tool, is_seed, seen_opt, &replies, &page_news, before, "kernel")
                .await
                .map_err(|e| format!("{e:#}"))?
                .map_err(|conflict| format!("observation commit conflict: {conflict:?}"))?;
            expected_cur = receipt.resulting_cursor_ref;
            if page.complete || page.continuation_ref.is_none() {
                break;
            }
            page_ref = page.continuation_ref;
        }

        self.drain_pending_deliveries(Utc::now()).await;
        Ok(())
    }
}
