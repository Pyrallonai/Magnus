//! Durable projection of `Ev::Attention` events: waits, many-to-many delivery
//! links, lease recovery, first-pending ambient gathering anchor, initiative
//! backoff, and rebuildable `DueIndex` construction (Revision 2 §2.1–§2.4).

use super::dispatch::{DueEntry, DueIndex, DueKind};
use super::{Change, DeliveryTarget, LeaseState};
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};

/// State machine for one durable delivery link (Revision 2 §2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryState {
    Pending,
    Claimed,
    Responded,
    Settled,
    Closed,
}

/// Active or cancelled durable wait registered on an objective.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitRecord {
    pub owner: String,
    pub objective_id: String,
    pub objective_revision: u64,
    pub wait_id: String,
    pub generation: u64,
    pub source_app: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub active: bool,
    pub seq: i64,
    pub changed_at: DateTime<Utc>,
}

/// Projected state of one durable delivery link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryItem {
    pub link_id: String,
    pub batch_id: String,
    pub owner: String,
    pub audience: String,
    pub binding_id: String,
    pub cause: String,
    pub source_id: String,
    pub source_revision: String,
    pub target_id: String,
    pub wait_generation: u64,
    pub target: DeliveryTarget,
    pub eligible_at: DateTime<Utc>,
    pub state: DeliveryState,
    pub claim_id: Option<String>,
    pub claim_generation: u64,
    pub claim_expires_at: Option<DateTime<Utc>>,
    pub run_id: Option<String>,
    pub attempt: u32,
}

impl DeliveryItem {
    pub fn is_ambient(&self) -> bool {
        matches!(self.target, DeliveryTarget::Ambient { .. })
    }

    pub fn reply_objective_id(&self) -> Option<&str> {
        match &self.target {
            DeliveryTarget::Reply { objective_id, .. } => Some(objective_id.as_str()),
            DeliveryTarget::Ambient { .. } => None,
        }
    }
}

/// Per-owner initiative backoff tracker (Revision 2 §2.3, Change 6 / R20).
/// Backs off after consecutive empty independent yields up to `max_intervals`
/// (initially 4 cadence intervals), resetting on any non-empty yield or new scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InitiativeState {
    pub consecutive_empty_yields: u32,
    pub last_yield_at: Option<DateTime<Utc>>,
    pub next_eligible_at: Option<DateTime<Utc>>,
}

impl InitiativeState {
    /// Record an independent initiative yield and compute the next eligible time.
    pub fn record_yield(&mut self, at: DateTime<Utc>, empty: bool, cadence_minutes: u32, max_intervals: u32) {
        self.last_yield_at = Some(at);
        if empty {
            self.consecutive_empty_yields = self.consecutive_empty_yields.saturating_add(1);
        } else {
            self.consecutive_empty_yields = 0;
        }
        let mult = if empty { self.consecutive_empty_yields.min(max_intervals.max(1)) } else { 1 };
        let mins = i64::from(cadence_minutes.max(1)) * i64::from(mult);
        self.next_eligible_at = Some(at + Duration::minutes(mins));
    }

    /// Reset backoff when a new scope, connection, or explicit return becomes available.
    pub fn reset_for_new_scope(&mut self, now: DateTime<Utc>) {
        self.consecutive_empty_yields = 0;
        self.next_eligible_at = Some(now);
    }

    pub fn is_eligible(&self, now: DateTime<Utc>) -> bool {
        self.next_eligible_at.is_none_or(|t| now >= t)
    }
}

/// Deduplication key for durable delivery links: `(binding_id, source_id, source_revision, target_id, wait_generation)`.
type LinkDedupeKey = (String, String, String, String, u64);

/// Event-sourced ledger for durable delivery and waits.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
    waits: BTreeMap<String, WaitRecord>,
    links: BTreeMap<String, DeliveryItem>,
    seen_links: BTreeSet<LinkDedupeKey>,
    /// Per-owner timestamp of the earliest currently pending ambient arrival
    /// (Revision 2 §2.3: sustained arrivals never reset the gathering window).
    first_pending_ambient: BTreeMap<String, DateTime<Utc>>,
    /// Per-owner durable initiative backoff state (projected from `Change::InitiativeUpdated`).
    initiative: BTreeMap<String, InitiativeState>,
}

impl Ledger {
    #[cfg(test)]
    pub fn apply(&mut self, c: &Change, at: DateTime<Utc>) {
        self.apply_with_seq(c, at, 0);
    }

    pub fn apply_with_seq(&mut self, c: &Change, at: DateTime<Utc>, seq: i64) {
        match c {
            Change::WaitChanged { owner, objective_id, objective_revision, wait_id, generation, source_app, due_at, expires_at, active, .. } => {
                // Generation fencing: ignore stale wait updates.
                if let Some(prev) = self.waits.get(wait_id) {
                    if *generation < prev.generation {
                        return;
                    }
                }
                self.waits.insert(
                    wait_id.clone(),
                    WaitRecord {
                        owner: owner.clone(),
                        objective_id: objective_id.clone(),
                        objective_revision: *objective_revision,
                        wait_id: wait_id.clone(),
                        generation: *generation,
                        source_app: source_app.clone(),
                        due_at: *due_at,
                        expires_at: *expires_at,
                        active: *active,
                        seq,
                        changed_at: at,
                    },
                );
                if !*active {
                    // Close pending/claimed links tied to cancelled wait generation.
                    for item in self.links.values_mut() {
                        let matches_wait = match &item.target {
                            DeliveryTarget::Reply { objective_id: oid, wait_generation: wg, .. } => oid == objective_id && *wg <= *generation,
                            DeliveryTarget::Ambient { .. } => false,
                        };
                        if matches_wait && matches!(item.state, DeliveryState::Pending | DeliveryState::Claimed) {
                            item.state = DeliveryState::Closed;
                        }
                    }
                }
            }
            Change::DeliveryBatch { batch_id, owner, audience, binding_id, cause, eligible_at, links, ambient_count, .. } => {
                let mut saw_ambient = *ambient_count > 0;
                for l in links {
                    let resolved_target = l.target.clone().unwrap_or_else(|| {
                        if l.target_id == "ambient" || cause == "ambient" {
                            DeliveryTarget::Ambient { audience: audience.clone() }
                        } else {
                            DeliveryTarget::Reply { objective_id: l.target_id.clone(), wait_id: l.target_id.clone(), wait_generation: l.wait_generation }
                        }
                    });
                    if matches!(resolved_target, DeliveryTarget::Ambient { .. }) {
                        saw_ambient = true;
                    }
                    let dedupe_target = match &resolved_target {
                        DeliveryTarget::Ambient { audience: aud } => format!("ambient:{aud}"),
                        DeliveryTarget::Reply { objective_id, wait_id, .. } => format!("reply:{objective_id}:{wait_id}"),
                    };
                    let key = (binding_id.clone(), l.source_id.clone(), l.source_revision.clone(), dedupe_target, l.wait_generation);
                    if !self.seen_links.insert(key) {
                        continue;
                    }
                    self.links.insert(
                        l.link_id.clone(),
                        DeliveryItem {
                            link_id: l.link_id.clone(),
                            batch_id: batch_id.clone(),
                            owner: owner.clone(),
                            audience: audience.clone(),
                            binding_id: binding_id.clone(),
                            cause: cause.clone(),
                            source_id: l.source_id.clone(),
                            source_revision: l.source_revision.clone(),
                            target_id: l.target_id.clone(),
                            wait_generation: l.wait_generation,
                            target: resolved_target,
                            eligible_at: *eligible_at,
                            state: DeliveryState::Pending,
                            claim_id: None,
                            claim_generation: 0,
                            claim_expires_at: None,
                            run_id: None,
                            attempt: 0,
                        },
                    );
                }
                if saw_ambient {
                    // Anchor gathering strictly to the FIRST pending ambient arrival; never reset on later arrivals.
                    self.first_pending_ambient.entry(owner.clone()).or_insert(at);
                }
                self.reset_initiative_for_new_scope(owner, at);
            }
            Change::DeliveryLease { claim_id, generation, attempt, link_ids, expires_at, run_id, state, .. } => {
                for id in link_ids {
                    let Some(item) = self.links.get_mut(id) else { continue };
                    if matches!(item.state, DeliveryState::Settled | DeliveryState::Closed) {
                        continue;
                    }
                    // Fence old workers by generation.
                    if *generation < item.claim_generation {
                        continue;
                    }
                    match state {
                        LeaseState::Claimed => {
                            if item.state == DeliveryState::Pending || (*generation > item.claim_generation) {
                                item.state = DeliveryState::Claimed;
                                item.claim_id = Some(claim_id.clone());
                                item.claim_generation = *generation;
                                item.claim_expires_at = Some(*expires_at);
                                item.run_id = run_id.clone();
                                item.attempt = *attempt;
                            }
                        }
                        LeaseState::Responded => {
                            if item.claim_id.as_deref() == Some(claim_id.as_str()) && *generation == item.claim_generation {
                                item.state = DeliveryState::Responded;
                            }
                        }
                        LeaseState::Abandoned => {
                            if item.claim_id.as_deref() == Some(claim_id.as_str()) && *generation == item.claim_generation && item.state == DeliveryState::Claimed {
                                item.state = DeliveryState::Pending;
                                item.claim_id = None;
                                item.claim_expires_at = None;
                            }
                        }
                        LeaseState::Closed => {
                            item.state = DeliveryState::Closed;
                        }
                    }
                }
            }
            Change::DeliverySettled { claim_id, owner, generation, covered_link_ids, uncovered_link_ids, .. } => {
                // Exact claim fence (Change 6 / R19): only the currently active
                // (claim_id, claim_generation) holder may settle or release a link.
                for id in covered_link_ids {
                    if let Some(item) = self.links.get_mut(id) {
                        if item.state == DeliveryState::Settled {
                            continue;
                        }
                        if matches!(item.state, DeliveryState::Claimed | DeliveryState::Responded)
                            && *generation == item.claim_generation
                            && item.claim_id.as_deref() == Some(claim_id.as_str())
                        {
                            item.state = DeliveryState::Settled;
                        }
                    }
                }
                for id in uncovered_link_ids {
                    if let Some(item) = self.links.get_mut(id) {
                        if matches!(item.state, DeliveryState::Claimed | DeliveryState::Responded)
                            && *generation == item.claim_generation
                            && item.claim_id.as_deref() == Some(claim_id.as_str())
                        {
                            item.state = DeliveryState::Pending;
                            item.claim_id = None;
                            item.claim_expires_at = None;
                        }
                    }
                }
                // Refresh ambient anchor for owner based on earliest remaining pending ambient item.
                let earliest_ambient = self.links.values().filter(|i| i.owner == *owner && i.is_ambient() && i.state == DeliveryState::Pending).map(|i| i.eligible_at).min();
                match earliest_ambient {
                    Some(t) => {
                        self.first_pending_ambient.insert(owner.clone(), t);
                    }
                    None => {
                        self.first_pending_ambient.remove(owner);
                    }
                }
            }
            Change::InitiativeUpdated { owner, consecutive_empty_yields, last_yield_at, next_eligible_at, .. } => {
                self.initiative.insert(
                    owner.clone(),
                    InitiativeState { consecutive_empty_yields: *consecutive_empty_yields, last_yield_at: *last_yield_at, next_eligible_at: *next_eligible_at },
                );
            }
        }
    }

    /// Deterministically reset initiative backoff during event projection when
    /// a new observation batch or active connection arrives.
    pub fn reset_initiative_for_new_scope(&mut self, owner: &str, at: DateTime<Utc>) {
        self.initiative.entry(owner.to_string()).or_default().reset_for_new_scope(at);
    }

    pub fn wait(&self, wait_id: &str) -> Option<&WaitRecord> {
        self.waits.get(wait_id)
    }

    pub fn active_waits_for_objective(&self, objective_id: &str) -> Vec<&WaitRecord> {
        self.waits.values().filter(|w| w.active && w.objective_id == objective_id).collect()
    }

    pub fn active_waits_for_owner(&self, owner: &str) -> Vec<&WaitRecord> {
        self.waits.values().filter(|w| w.active && w.owner == owner).collect()
    }

    pub fn link(&self, link_id: &str) -> Option<&DeliveryItem> {
        self.links.get(link_id)
    }

    pub fn pending_for_owner(&self, owner: &str) -> Vec<&DeliveryItem> {
        self.links.values().filter(|i| i.owner == owner && i.state == DeliveryState::Pending).collect()
    }

    #[cfg(test)]
    pub fn pending_for_target(&self, target_id: &str) -> Vec<&DeliveryItem> {
        self.links.values().filter(|i| i.reply_objective_id() == Some(target_id) && i.state == DeliveryState::Pending).collect()
    }

    /// All persisted reply delivery links targeting `objective_id` (regardless of
    /// whether already claimed/settled), excluding closed/cancelled links.
    pub fn reply_links_for_objective(&self, objective_id: &str) -> Vec<&DeliveryItem> {
        self.links.values().filter(|i| i.reply_objective_id() == Some(objective_id) && i.state != DeliveryState::Closed).collect()
    }

    /// Expired claimed links eligible for lease reclamation at `now`.
    pub fn expired_claims(&self, now: DateTime<Utc>) -> Vec<&DeliveryItem> {
        self.links.values().filter(|i| i.state == DeliveryState::Claimed && i.claim_expires_at.is_some_and(|exp| exp <= now)).collect()
    }

    /// Links currently claimed or responded under `run_id`.
    pub fn claimed_for_run(&self, run_id: &str) -> Vec<&DeliveryItem> {
        self.links.values().filter(|i| matches!(i.state, DeliveryState::Claimed | DeliveryState::Responded) && i.run_id.as_deref() == Some(run_id)).collect()
    }

    /// Timestamp of the first pending ambient arrival for `owner`, if any.
    pub fn first_pending_ambient_at(&self, owner: &str) -> Option<DateTime<Utc>> {
        self.first_pending_ambient.get(owner).copied()
    }

    /// Whether ambient arrivals for `owner` are still within the capped gathering
    /// window anchored to the FIRST pending item (Revision 2 §2.3).
    /// `gather_minutes == 0` disables gathering immediately.
    pub fn ambient_gathering(&self, owner: &str, now: DateTime<Utc>, gather_minutes: u32) -> bool {
        if gather_minutes == 0 {
            return false;
        }
        self.first_pending_ambient.get(owner).is_some_and(|first| now < *first + Duration::minutes(i64::from(gather_minutes)))
    }

    pub fn initiative(&self, owner: &str) -> Option<&InitiativeState> {
        self.initiative.get(owner)
    }

    /// Rebuild the ordered `DueIndex` cleanly from durable state (e.g. after restart).
    pub fn rebuild_due_index(&self) -> DueIndex {
        let mut idx = DueIndex::default();
        for w in self.waits.values().filter(|w| w.active) {
            if let Some(due_at) = w.due_at {
                idx.insert(DueEntry { eligible_at: due_at, owner: w.owner.clone(), kind: DueKind::WaitDue, target: w.wait_id.clone(), generation: w.generation });
            }
        }
        for item in self.links.values().filter(|i| i.state == DeliveryState::Pending) {
            let kind = if item.is_ambient() { DueKind::AmbientBatch } else { DueKind::RegisteredReply };
            idx.insert(DueEntry { eligible_at: item.eligible_at, owner: item.owner.clone(), kind, target: item.link_id.clone(), generation: item.wait_generation });
        }
        idx
    }
}

impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        let p = who.person.as_str();
        self.waits.retain(|_, w| w.owner != p);
        let removed_bindings: BTreeSet<String> = self.links.values().filter(|i| i.owner == p).map(|i| i.binding_id.clone()).collect();
        self.links.retain(|_, i| i.owner != p);
        if !removed_bindings.is_empty() {
            self.seen_links.retain(|(b, ..)| !removed_bindings.contains(b));
        }
        self.first_pending_ambient.remove(p);
        self.initiative.remove(p);
    }
}
