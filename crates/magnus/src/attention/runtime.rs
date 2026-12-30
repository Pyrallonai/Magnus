//! Live runtime wiring for durable delivery leases, settlement, lease
//! reclamation, ordered `DueIndex` draining, and `InitiativeState` backoff
//! (Revision 2 §2.1–§2.4).

use super::dispatch::DueKind;
use super::state::{DeliveryItem, DeliveryState, WaitRecord};
use super::{Change, LeaseState};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::state::Status;
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Lease duration in seconds for a claimed delivery batch before expiration reclamation.
pub const DELIVERY_LEASE_TTL_SECS: i64 = 900;

/// Maximum number of delivery links claimed and inlined into a single wake (Change 6 / R18).
/// Any pending links beyond this cap remain `Pending` with their original `eligible_at` age
/// so unsurfaced items are never claimed or settled.
pub const MAX_VISIBLE_REFS_PER_CLAIM: usize = 25;

/// Pending durable links bundled to be claimed atomically with a wake run.
#[derive(Clone, Debug)]
pub(crate) struct DeliveryClaim {
    pub claim_id: String,
    pub owner: String,
    pub generation: u64,
    pub attempt: u32,
    pub link_ids: Vec<String>,
    pub expires_at: DateTime<Utc>,
}

impl DeliveryClaim {
    pub(crate) fn into_lease_event(self, run_id: Option<String>) -> Ev {
        Ev::Attention(Change::DeliveryLease {
            v: 1,
            claim_id: self.claim_id,
            owner: self.owner,
            generation: self.generation,
            attempt: self.attempt,
            link_ids: self.link_ids,
            expires_at: self.expires_at,
            run_id,
            state: LeaseState::Claimed,
            reason: None,
        })
    }
}

/// Format neutral, bounded source reference lines from durable delivery links so
/// Magnus sees every claimed `(source_id, source_revision, feed)` reference.
pub(crate) fn format_delivery_refs(items: &[DeliveryItem], remaining_pending: usize) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for item in items.iter().take(MAX_VISIBLE_REFS_PER_CLAIM) {
        lines.push(format!("- source={} rev={} feed={}", item.source_id, item.source_revision, item.binding_id));
    }
    if remaining_pending > 0 {
        lines.push(format!("- ({remaining_pending} additional pending items remain queued for subsequent wakes)"));
    }
    format!("Changed source references:\n{}\n\n", lines.join("\n"))
}

/// Extract the connector app name from a `binding_id` (`legacy:{owner}:{app}:{tool}` or `feed:...`).
fn app_from_binding(binding_id: &str) -> &str {
    if let Some(rest) = binding_id.strip_prefix("legacy:") {
        let mut parts = rest.splitn(4, ':');
        let _owner = parts.next();
        if let Some(app) = parts.next() {
            if !app.is_empty() {
                return app;
            }
        }
    }
    "connected source"
}

pub(crate) fn build_claim(owner: &str, items: &[DeliveryItem], now: DateTime<Utc>) -> DeliveryClaim {
    let capped: Vec<&DeliveryItem> = items.iter().take(MAX_VISIBLE_REFS_PER_CLAIM).collect();
    let max_gen = capped.iter().map(|i| i.claim_generation).max().unwrap_or(0);
    let max_attempt = capped.iter().map(|i| i.attempt).max().unwrap_or(0);
    DeliveryClaim {
        claim_id: new_id("dclaim"),
        owner: owner.to_string(),
        generation: max_gen.saturating_add(1),
        attempt: max_attempt.saturating_add(1),
        link_ids: capped.iter().map(|i| i.link_id.clone()).collect(),
        expires_at: now + Duration::seconds(DELIVERY_LEASE_TTL_SECS),
    }
}

type LeaseGroup = (String, String, u64, u32, Vec<String>);
type ReplyGroup = (String, String, Vec<DeliveryItem>);
type AmbientGroup = (String, Vec<DeliveryItem>);

impl Kernel {
    /// Reclaim expired `DeliveryLease` claims whose associated run is no longer
    /// active and has no unresolved external mutation intent (Revision 2 §2.2).
    pub(crate) async fn reclaim_expired_leases(&self, now: DateTime<Utc>) {
        let to_reclaim: Vec<LeaseGroup> = self.read(|s| {
            let mut grouped: BTreeMap<(String, String, u64, u32), Vec<String>> = BTreeMap::new();
            for item in s.attention.expired_claims(now) {
                let Some(ref claim_id) = item.claim_id else { continue };
                // Never reclaim while the associated run is still live or has an unresolved write intent.
                if let Some(ref run_id) = item.run_id {
                    if let Some(run) = s.runs.get(run_id) {
                        if run.status == Status::Running || run.intents.values().any(|i| i.result.is_none()) {
                            continue;
                        }
                    }
                }
                grouped.entry((claim_id.clone(), item.owner.clone(), item.claim_generation, item.attempt)).or_default().push(item.link_id.clone());
            }
            grouped.into_iter().map(|((cid, owner, gen, att), links)| (cid, owner, gen, att, links)).collect()
        });
        for (claim_id, owner, generation, attempt, link_ids) in to_reclaim {
            let ev = Ev::Attention(Change::DeliveryLease {
                v: 1,
                claim_id,
                owner,
                generation,
                attempt,
                link_ids,
                expires_at: now,
                run_id: None,
                state: LeaseState::Abandoned,
                reason: Some("lease_expired".into()),
            });
            if let Err(e) = self.emit("kernel", ev).await {
                tracing::warn!("failed to reclaim expired delivery lease: {e:#}");
            }
        }
    }

    /// Return a cached rebuildable `DueIndex` covering `RegisteredReply`,
    /// `WaitDue`, `AmbientBatch`, `Initiative`, and `Poll` entries, rebuilt
    /// only when the event log sequence or people/connector set changes.
    pub(crate) fn due_index_snapshot(&self) -> super::DueIndex {
        let seq = self.last_seq();
        let people = self.people().ids();
        let connectors = self.connectors();
        let vault_rev = self.vault.revision();
        let key = (seq, people.len(), connectors.len(), vault_rev);
        {
            let guard = self.due_index_cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.0 == key {
                return guard.1.clone();
            }
        }
        let idx = self.read(|s| {
            let mut idx = s.attention.rebuild_due_index();
            if self.cfg.proactive.on {
                // Index Poll deadlines only for connected, non-halted (person × connector × watch)
                // so unconnected apps never pin next_sweep_wait to 500ms or trigger vault scans.
                for c in &connectors {
                    let watches: Vec<_> = c.watch.iter().filter(|w| w.poll_minutes.is_some()).collect();
                    if watches.is_empty() {
                        continue;
                    }
                    for person in &people {
                        let held_all = crate::halts::may_proceed(s, &crate::halts::Subject::person_app(person, None), crate::halts::Phase::Call).is_some();
                        let held_app = crate::halts::may_proceed(s, &crate::halts::Subject::person_app(person, Some(&c.name)), crate::halts::Phase::Call).is_some();
                        if held_all || held_app || !self.connected(c, person) || self.watch_account_in(s, c, person).is_none() {
                            continue;
                        }
                        for w in &watches {
                            let mins = w.poll_minutes.unwrap_or(1).max(1) as i64;
                            let target = format!("{}\0{}", c.name, w.tool);
                            let eligible_at = s.watch.last_polled(person, &c.name, &w.tool).map(|t| t + Duration::minutes(mins)).unwrap_or(DateTime::UNIX_EPOCH);
                            idx.insert(super::DueEntry { eligible_at, owner: person.clone(), kind: DueKind::Poll, target, generation: 0 });
                        }
                    }
                }
                // Index Initiative windows for active non-halted people from durable cadence + backoff state.
                for person in &people {
                    let held = crate::halts::may_proceed(s, &crate::halts::Subject::new_work(person), crate::halts::Phase::Start).is_some();
                    if held || s.reviewing(person) {
                        continue;
                    }
                    let prefs = s.identity.preferences_of(person).unwrap_or(&serde_json::Value::Null);
                    let st = crate::proactive::settings(&self.cfg.proactive, prefs);
                    let cadence_next = s.inbox.reviews_last().get(person).map(|t| *t + Duration::minutes(i64::from(st.every_minutes.max(1))));
                    let backoff_next = s.attention.initiative(person).and_then(|st| st.next_eligible_at);
                    let raw_eligible = match (cadence_next, backoff_next) {
                        (Some(c), Some(b)) => c.max(b),
                        (Some(c), None) => c,
                        (None, Some(b)) => b,
                        (None, None) => DateTime::UNIX_EPOCH,
                    };
                    let now_ref = Utc::now();
                    let today = crate::proactive::day_key(now_ref, st.tz);
                    let overnight_done = s.inbox.reviews_overnight().get(person).map(String::as_str) == Some(today.as_str());
                    let eligible_at = match crate::proactive::window_next_start(raw_eligible.max(now_ref), st.tz, st.working) {
                        Some(next_work) if overnight_done => next_work,
                        _ => raw_eligible,
                    };
                    idx.insert(super::DueEntry { eligible_at, owner: person.clone(), kind: DueKind::Initiative, target: "cadence".into(), generation: 0 });
                }
            }
            idx
        });
        let mut guard = self.due_index_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (key, idx.clone());
        idx
    }

    /// Return `(person, connector_name, tool_name)` tuples whose `DueKind::Poll`
    /// entry in the cached `DueIndex` is eligible at or before `now`.
    pub(crate) fn due_polls(&self, now: DateTime<Utc>) -> Vec<(String, String, String)> {
        self.due_index_snapshot()
            .due_at(now)
            .into_iter()
            .filter(|e| e.kind == DueKind::Poll)
            .filter_map(|e| {
                let (app, tool) = e.target.split_once('\0')?;
                Some((e.owner, app.to_string(), tool.to_string()))
            })
            .collect()
    }

    /// Return owners whose `DueKind::Initiative` entry in the cached `DueIndex`
    /// is eligible at or before `now`.
    pub(crate) fn due_initiatives(&self, now: DateTime<Utc>) -> std::collections::BTreeSet<String> {
        self.due_index_snapshot().due_at(now).into_iter().filter(|e| e.kind == DueKind::Initiative).map(|e| e.owner).collect()
    }

    /// Drain eligible pending durable deliveries and due waits from the ordered
    /// `DueIndex` (`RegisteredReply` -> `WaitDue` -> `AmbientBatch`, Revision 2 §2.2–§2.3).
    /// Each claim is strictly capped at [`MAX_VISIBLE_REFS_PER_CLAIM`] oldest items so
    /// unsurfaced links remain `Pending` with their original `eligible_at` age.
    pub(crate) async fn drain_pending_deliveries(self: &Arc<Self>, now: DateTime<Utc>) {
        if !self.cfg.proactive.on {
            return;
        }
        let gather = self.cfg.proactive.arrival_gather_minutes.unwrap_or(crate::wake_budget::ARRIVAL_GATHER_MINUTES);
        let idx = self.due_index_snapshot();
        let due = idx.due_at(now);
        struct DrainPlan {
            replies: Vec<ReplyGroup>,
            waits_due: Vec<(String, String)>,
            standalone_due: Vec<WaitRecord>,
            ambient: Vec<AmbientGroup>,
        }
        let plan = self.read(|s| {
            let mut reply_map: BTreeMap<(String, String), Vec<DeliveryItem>> = BTreeMap::new();
            let mut waits_due: Vec<(String, String)> = Vec::new();
            let mut standalone_due: Vec<WaitRecord> = Vec::new();
            let mut ambient_owners: BTreeSet<String> = BTreeSet::new();
            for entry in due {
                match entry.kind {
                    DueKind::RegisteredReply => {
                        let Some(item) = s.attention.link(&entry.target) else { continue };
                        if item.state == DeliveryState::Pending {
                            let obj_id = item.reply_objective_id().unwrap_or(&item.target_id).to_string();
                            if s.open_work.get(&obj_id).is_some_and(|i| i.paused || !i.status.open()) {
                                continue;
                            }
                            reply_map.entry((item.owner.clone(), obj_id)).or_default().push(item.clone());
                        }
                    }
                    DueKind::WaitDue => {
                        if let Some(w) = s.attention.wait(&entry.target).filter(|w| w.active && w.generation == entry.generation) {
                            if let Some(i) = s.open_work.get(&w.objective_id) {
                                if i.status.open() && !i.paused && !i.woken.contains(&crate::open_work::Why::Due) && !s.reviewing(&w.owner) {
                                    waits_due.push((w.owner.clone(), w.objective_id.clone()));
                                }
                            } else if !s.reviewing(&w.owner) {
                                standalone_due.push(w.clone());
                            }
                        }
                    }
                    DueKind::AmbientBatch => {
                        let Some(item) = s.attention.link(&entry.target) else { continue };
                        if item.state == DeliveryState::Pending {
                            ambient_owners.insert(item.owner.clone());
                        }
                    }
                    DueKind::Initiative | DueKind::Poll => {}
                }
            }
            let replies = reply_map
                .into_iter()
                .map(|((owner, target), mut items)| {
                    items.sort_by(|a, b| (a.eligible_at, &a.link_id).cmp(&(b.eligible_at, &b.link_id)));
                    (owner, target, items)
                })
                .collect();
            let mut ambient = Vec::new();
            for owner in ambient_owners {
                if s.reviewing(&owner) || crate::wake_budget::gathering(s, &owner, now, gather) {
                    continue;
                }
                let mut items: Vec<DeliveryItem> = s.attention.pending_for_owner(&owner).into_iter().filter(|i| i.is_ambient() && i.eligible_at <= now).cloned().collect();
                items.sort_by(|a, b| (a.eligible_at, &a.link_id).cmp(&(b.eligible_at, &b.link_id)));
                if !items.is_empty() {
                    ambient.push((owner, items));
                }
            }
            DrainPlan { replies, waits_due, standalone_due, ambient }
        });

        for (owner, work_id, items) in plan.replies {
            let total = items.len();
            let claimed_items: Vec<DeliveryItem> = items.into_iter().take(MAX_VISIBLE_REFS_PER_CLAIM).collect();
            let remaining = total.saturating_sub(claimed_items.len());
            let refs = format_delivery_refs(&claimed_items, remaining);
            let claim = build_claim(&owner, &claimed_items, now);
            let has_work = self.read(|s| s.open_work.get(&work_id).is_some());
            if has_work {
                let why = crate::open_work::Why::Replied;
                let _ = self.start_review_with_delivery(&owner, crate::open_work::reason(&work_id, why), None, Some((work_id, why)), Some(refs), Some(claim)).await;
            } else {
                let _ = self.start_review_with_delivery(&owner, format!("attention reply {work_id}"), None, None, Some(refs), Some(claim)).await;
            }
        }

        for (owner, work_id) in plan.waits_due {
            let why = crate::open_work::Why::Due;
            let _ = self.start_review_with_delivery(&owner, crate::open_work::reason(&work_id, why), None, Some((work_id, why)), None, None).await;
        }

        for w in plan.standalone_due {
            let _ = self.start_standalone_wait_wake(&w).await;
        }

        for (owner, items) in plan.ambient {
            let total = items.len();
            let claimed_items: Vec<DeliveryItem> = items.into_iter().take(MAX_VISIBLE_REFS_PER_CLAIM).collect();
            let remaining = total.saturating_sub(claimed_items.len());
            let refs = format_delivery_refs(&claimed_items, remaining);
            let app = claimed_items.first().map(|i| app_from_binding(&i.binding_id)).unwrap_or("connected source");
            let reason = format!("{} new in {app}", claimed_items.len());
            let claim = build_claim(&owner, &claimed_items, now);
            let _ = self.start_review_with_delivery(&owner, reason, None, None, Some(refs), Some(claim)).await;
        }
    }

    /// Compute the next wakeup duration for `Kernel::sweep` using the cached
    /// ordered `DueIndex` plus active timers/schedules/plans, bounded to `[min_tick, max_recovery]`.
    pub(crate) fn next_sweep_wait(&self, now: DateTime<Utc>, min_tick: std::time::Duration, max_recovery: std::time::Duration) -> std::time::Duration {
        let indexed_next = self.due_index_snapshot().next_wake_at();
        let earliest = self.read(|s| {
            // Active running runs or active due items stay responsive at min_tick.
            if s.runs.values().any(|r| r.status == Status::Running) {
                return Some(now);
            }
            let mut next: Option<DateTime<Utc>> = indexed_next;
            let mut consider = |t: DateTime<Utc>| {
                next = Some(match next {
                    Some(cur) => cur.min(t),
                    None => t,
                });
            };
            for r in s.runs.values() {
                if r.status == Status::Suspended {
                    if let Some(t) = r.wait_until {
                        consider(t);
                    }
                }
            }
            for sc in s.arrangements.schedules().values().filter(|sc| sc.paused.is_none()) {
                if let Some(t) = sc.next_due() {
                    consider(t);
                }
            }
            for st in s.staged.plans_due(now + Duration::seconds(max_recovery.as_secs() as i64)) {
                if let Some(p) = st.plan {
                    consider(p.at);
                }
            }
            if let Some(t) = s.staged.next_grace_due() {
                consider(t);
            }
            if let Some(t) = crate::shared::peer_handoff::next_peer_ask_deadline(s) {
                consider(t);
            }
            next
        });
        match earliest {
            Some(t) if t <= now => min_tick,
            Some(t) => {
                let delta = (t - now).to_std().unwrap_or(min_tick);
                delta.clamp(min_tick, max_recovery)
            }
            None => max_recovery,
        }
    }

    /// Whether an independent cadence initiative window is currently eligible for
    /// `person` under durable `InitiativeState` empty-window backoff (Change 6 / R20).
    pub(crate) fn initiative_eligible(&self, person: &str, now: DateTime<Utc>) -> bool {
        self.read(|s| s.attention.initiative(person).is_none_or(|st| st.is_eligible(now)))
    }

    /// Persist updated `InitiativeState` after an independent cadence run ends so
    /// consecutive empty yields back off across restarts up to `empty_window_max_intervals`.
    pub(crate) async fn record_initiative_completion(&self, run_id: &str, now: DateTime<Utc>) {
        let info = self.read(|s| {
            let r = s.runs.get(run_id)?;
            let t = s.tasks.get(&r.task)?;
            if !t.review || s.inbox.review_reason_of(run_id) != Some("cadence") {
                return None;
            }
            let prefs = s.identity.preferences_of(&r.person).unwrap_or(&serde_json::Value::Null);
            let cadence_minutes = crate::proactive::settings(&self.cfg.proactive, prefs).every_minutes;
            let empty = r.results.is_empty();
            let mut next_state = s.attention.initiative(&r.person).cloned().unwrap_or_default();
            let max_intervals = self.cfg.proactive.capacity.empty_window_max_intervals;
            next_state.record_yield(now, empty, cadence_minutes, max_intervals);
            Some((r.person.clone(), next_state))
        });
        let Some((person, next_state)) = info else { return };
        let ev = Ev::Attention(Change::InitiativeUpdated {
            v: 1,
            owner: person,
            consecutive_empty_yields: next_state.consecutive_empty_yields,
            last_yield_at: next_state.last_yield_at,
            next_eligible_at: next_state.next_eligible_at,
        });
        if let Err(e) = self.emit("kernel", ev).await {
            tracing::warn!("failed to persist initiative completion for {run_id}: {e:#}");
        }
    }
}
