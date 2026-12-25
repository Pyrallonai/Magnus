//! Live runtime wiring for durable delivery leases, settlement, lease
//! reclamation, ordered `DueIndex` draining, and `InitiativeState` backoff
//! (Revision 2 §2.1–§2.4).

use super::dispatch::DueKind;
use super::state::{DeliveryItem, DeliveryState};
use super::{Change, LeaseState};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::state::Status;
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Lease duration in seconds for a claimed delivery batch before expiration reclamation.
pub const DELIVERY_LEASE_TTL_SECS: i64 = 900;

/// Maximum number of individual changed source references inlined into a wake prompt.
pub const MAX_DELIVERY_REFS_INLINE: usize = 25;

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
/// Magnus sees the actual changed IDs/revisions rather than a bare item count.
pub(crate) fn format_delivery_refs(items: &[DeliveryItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for item in items.iter().take(MAX_DELIVERY_REFS_INLINE) {
        lines.push(format!("- source={} rev={} feed={}", item.source_id, item.source_revision, item.binding_id));
    }
    if items.len() > MAX_DELIVERY_REFS_INLINE {
        lines.push(format!("- ({} additional references omitted; page or read source for full list)", items.len() - MAX_DELIVERY_REFS_INLINE));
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

fn build_claim(owner: &str, items: &[DeliveryItem], now: DateTime<Utc>) -> DeliveryClaim {
    let max_gen = items.iter().map(|i| i.claim_generation).max().unwrap_or(0);
    let max_attempt = items.iter().map(|i| i.attempt).max().unwrap_or(0);
    DeliveryClaim {
        claim_id: new_id("dclaim"),
        owner: owner.to_string(),
        generation: max_gen.saturating_add(1),
        attempt: max_attempt.saturating_add(1),
        link_ids: items.iter().map(|i| i.link_id.clone()).collect(),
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

    /// Settle or abandon every durable delivery link bound to `run_id` when
    /// that run reaches a terminal state (Revision 2 §2.2, §2.4):
    /// - Completed with a response -> `Responded` + `DeliverySettled`
    /// - Failed/cancelled before response -> `Abandoned` (returns to `Pending`).
    pub(crate) async fn settle_run_deliveries(&self, run_id: &str) {
        let (responded, groups): (bool, Vec<LeaseGroup>) = self.read(|s| {
            let responded = s.runs.get(run_id).is_some_and(|r| r.status == Status::Completed && !r.replies.is_empty());
            let mut grouped: BTreeMap<(String, String, u64, u32), Vec<String>> = BTreeMap::new();
            for item in s.attention.claimed_for_run(run_id) {
                let Some(ref claim_id) = item.claim_id else { continue };
                grouped.entry((claim_id.clone(), item.owner.clone(), item.claim_generation, item.attempt)).or_default().push(item.link_id.clone());
            }
            (responded, grouped.into_iter().map(|((cid, owner, gen, att), links)| (cid, owner, gen, att, links)).collect())
        });
        if groups.is_empty() {
            return;
        }
        let now = Utc::now();
        for (claim_id, owner, generation, attempt, link_ids) in groups {
            let evs = if responded {
                vec![
                    (
                        "kernel",
                        Ev::Attention(Change::DeliveryLease {
                            v: 1,
                            claim_id: claim_id.clone(),
                            owner: owner.clone(),
                            generation,
                            attempt,
                            link_ids: link_ids.clone(),
                            expires_at: now,
                            run_id: Some(run_id.to_string()),
                            state: LeaseState::Responded,
                            reason: None,
                        }),
                    ),
                    (
                        "kernel",
                        Ev::Attention(Change::DeliverySettled {
                            v: 1,
                            claim_id,
                            owner,
                            generation,
                            covered_link_ids: link_ids,
                            uncovered_link_ids: Vec::new(),
                            receipt_kind: "run_completed".into(),
                        }),
                    ),
                ]
            } else {
                vec![(
                    "kernel",
                    Ev::Attention(Change::DeliveryLease {
                        v: 1,
                        claim_id,
                        owner,
                        generation,
                        attempt,
                        link_ids,
                        expires_at: now,
                        run_id: Some(run_id.to_string()),
                        state: LeaseState::Abandoned,
                        reason: Some("run_ended_without_response".into()),
                    }),
                )]
            };
            if let Err(e) = self.emit_all(evs).await {
                tracing::warn!("delivery settlement for run {run_id} failed: {e:#}");
            }
        }
    }

    /// Drain eligible pending durable deliveries from the ordered `DueIndex`
    /// (`RegisteredReply` before `AmbientBatch`, Revision 2 §2.2–§2.3).
    /// Links whose launch is deferred by capacity or active review remain
    /// `Pending` in `s.attention` across subsequent empty provider pages.
    pub(crate) async fn drain_pending_deliveries(self: &Arc<Self>, now: DateTime<Utc>) {
        if !self.cfg.proactive.on {
            return;
        }
        let gather = self.cfg.proactive.arrival_gather_minutes.unwrap_or(crate::wake_budget::ARRIVAL_GATHER_MINUTES);
        let (reply_groups, ambient_groups): (Vec<ReplyGroup>, Vec<AmbientGroup>) = self.read(|s| {
            let idx = s.attention.rebuild_due_index();
            let due = idx.due_at(now);
            let mut reply_map: BTreeMap<(String, String), Vec<DeliveryItem>> = BTreeMap::new();
            let mut ambient_owners: BTreeSet<String> = BTreeSet::new();
            for entry in due {
                let Some(item) = s.attention.link(&entry.target) else { continue };
                if item.state != DeliveryState::Pending {
                    continue;
                }
                match entry.kind {
                    DueKind::RegisteredReply => {
                        reply_map.entry((item.owner.clone(), item.target_id.clone())).or_default().push(item.clone());
                    }
                    DueKind::AmbientBatch => {
                        ambient_owners.insert(item.owner.clone());
                    }
                    _ => {}
                }
            }
            let replies = reply_map.into_iter().map(|((owner, target), items)| (owner, target, items)).collect();
            let mut ambient = Vec::new();
            for owner in ambient_owners {
                if s.reviewing(&owner) || crate::wake_budget::gathering(s, &owner, now, gather) {
                    continue;
                }
                let items: Vec<DeliveryItem> = s.attention.pending_for_owner(&owner).into_iter().filter(|i| i.cause == "ambient" && i.eligible_at <= now).cloned().collect();
                if !items.is_empty() {
                    ambient.push((owner, items));
                }
            }
            (replies, ambient)
        });

        for (owner, work_id, items) in reply_groups {
            let refs = format_delivery_refs(&items);
            let claim = build_claim(&owner, &items, now);
            let why = crate::open_work::Why::Replied;
            let _ = self.start_review_with_delivery(&owner, crate::open_work::reason(&work_id, why), None, Some((work_id, why)), Some(refs), Some(claim)).await;
        }

        for (owner, items) in ambient_groups {
            let refs = format_delivery_refs(&items);
            let app = items.first().map(|i| app_from_binding(&i.binding_id)).unwrap_or("connected source");
            let reason = format!("{} new in {app}", items.len());
            let claim = build_claim(&owner, &items, now);
            let _ = self.start_review_with_delivery(&owner, reason, None, None, Some(refs), Some(claim)).await;
        }
    }

    /// Compute the next wakeup duration for `Kernel::sweep` using the ordered
    /// `DueIndex` plus active timers/schedules/plans, bounded to `[min_tick, max_recovery]`.
    pub(crate) fn next_sweep_wait(&self, now: DateTime<Utc>, min_tick: std::time::Duration, max_recovery: std::time::Duration) -> std::time::Duration {
        let earliest = self.read(|s| {
            // Active running runs or active due items stay responsive at min_tick.
            if s.runs.values().any(|r| r.status == Status::Running) {
                return Some(now);
            }
            let mut next: Option<DateTime<Utc>> = s.attention.rebuild_due_index().next_wake_at();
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
    /// `person` under `InitiativeState` empty-window backoff (Revision 2 §2.3).
    pub(crate) fn initiative_eligible(&self, person: &str, now: DateTime<Utc>) -> bool {
        self.initiative_states.lock().unwrap_or_else(|e| e.into_inner()).get(person).is_none_or(|st| st.is_eligible(now))
    }

    /// Record completion of an independent cadence run so consecutive empty
    /// yields back off up to `empty_window_max_intervals` cadence intervals.
    pub(crate) fn record_initiative_completion(&self, run_id: &str, now: DateTime<Utc>) {
        let info = self.read(|s| {
            let r = s.runs.get(run_id)?;
            let t = s.tasks.get(&r.task)?;
            if !t.review || s.inbox.review_reason_of(run_id) != Some("cadence") {
                return None;
            }
            let prefs = s.identity.preferences_of(&r.person).unwrap_or(&serde_json::Value::Null);
            let cadence_minutes = crate::proactive::settings(&self.cfg.proactive, prefs).every_minutes;
            let empty = r.results.is_empty();
            Some((r.person.clone(), empty, cadence_minutes))
        });
        let Some((person, empty, cadence_minutes)) = info else { return };
        let max_intervals = self.cfg.proactive.capacity.empty_window_max_intervals;
        self.initiative_states.lock().unwrap_or_else(|e| e.into_inner()).entry(person).or_default().record_yield(now, empty, cadence_minutes, max_intervals);
    }

    /// Reset `InitiativeState` backoff when a new connection or durable batch arrives.
    pub(crate) fn reset_initiative_scope(&self, person: &str, now: DateTime<Utc>) {
        self.initiative_states.lock().unwrap_or_else(|e| e.into_inner()).entry(person.to_string()).or_default().reset_for_new_scope(now);
    }
}
