//! Evidence-backed trust graduation streaks for staged actions (Phase 2C).
//!
//! Tracks consecutive unedited `Resolution::Sent` approvals per
//! `(person, app, tool, target)` (both exact recipient and non-public corporate
//! email domain). Any `Resolution::Edited` or `Resolution::Discarded` resets
//! the streak to zero so only genuinely frictionless, unedited approvals
//! surface a graduation hint on `GET /v1/staged`.

use super::{Resolution, StagedItem};
use crate::envelope::Destination;
use crate::rules::Effect;
use crate::state::State;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Consecutive unedited `Resolution::Sent` approvals required before surfacing a graduation hint.
pub const TRUST_STREAK_THRESHOLD: u32 = 3;

/// Default undo grace window (in seconds) suggested when graduating a streak into a standing rule.
pub const DEFAULT_SUGGESTED_GRACE_SECS: u64 = 300;

/// Key: `(person, app, tool, canonical_target)`.
type StreakKey = (String, String, String, String);

#[derive(Clone, Debug, Default)]
pub struct StreakTracker {
    counts: BTreeMap<StreakKey, u32>,
}

impl crate::forget::Forget for StreakTracker {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.counts.retain(|(person, _, _, _), _| !who.is(person));
    }
}

impl StreakTracker {
    /// Update streaks from one staged item resolution.
    /// Unattended kernel dispatches (`kernel`, `kernel:grace`) never count as
    /// manual human approvals.
    pub fn record_resolution(&mut self, item: &StagedItem, outcome: Resolution, by: &str) {
        if !by.starts_with("person:") {
            return;
        }
        let targets = item_targets(item);
        if targets.is_empty() {
            return;
        }
        for (_, target) in targets {
            let key = (item.person.clone(), item.app.clone(), item.tool.clone(), target);
            match outcome {
                Resolution::Sent => {
                    let entry = self.counts.entry(key).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
                Resolution::Edited | Resolution::Discarded => {
                    self.counts.remove(&key);
                }
                Resolution::SentExternally | Resolution::DeletedExternally | Resolution::Replied => {}
            }
        }
    }

    /// Current consecutive unedited approval count for `(person, app, tool, target)`.
    pub fn streak(&self, person: &str, app: &str, tool: &str, target: &str) -> u32 {
        self.counts.get(&(person.to_string(), app.to_string(), tool.to_string(), target.to_string())).copied().unwrap_or(0)
    }
}

/// Extract `(scope_name, canonical_target)` pairs for a staged item's destinations.
/// Includes each exact recipient and any non-public corporate email domain (`@domain`).
pub(crate) fn item_targets(item: &StagedItem) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for prov in &item.provenance {
        let norm = crate::rules::normalized(&prov.destination);
        if norm.is_empty() {
            continue;
        }
        if !out.iter().any(|(_, t)| t == &norm) {
            out.push(("recipient", norm.clone()));
        }
        if let Some(Destination::Email { domain, .. }) = Destination::parse_for_app(&item.app, &prov.destination) {
            let dom_pat = format!("@{domain}");
            // Only suggest corporate / non-public domains allowed by `DestinationPattern::parse`.
            if crate::rule_patterns::DestinationPattern::parse(&dom_pat, Effect::Allow).is_ok() && !out.iter().any(|(_, t)| t == &dom_pat) {
                out.push(("domain", dom_pat));
            }
        }
    }
    out
}

/// Return a graduation hint for `item` on `GET /v1/staged` when:
/// - `item` is a plain staged action (not already planned or under a grace-window reservation);
/// - at least one recipient or non-public corporate domain reached `TRUST_STREAK_THRESHOLD`
///   consecutive unedited `Resolution::Sent` approvals;
/// - no live allow rule already covers `(app, tool, destination)`.
pub(crate) fn graduation_hint_for(s: &State, item: &StagedItem) -> Option<Value> {
    if item.plan.is_some() || item.reservation.is_some() {
        return None;
    }
    let rules = s.rules.of(&item.person);
    let already_covered = |target: &str| {
        rules.iter().any(|r| {
            r.live()
                && r.effect() == Effect::Allow
                && r.compiled.as_ref().is_some_and(|c| {
                    c.connector == item.app
                        && c.tool == item.tool
                        && (c.destinations.iter().any(|d| d == target) || crate::rule_patterns::compiled_destinations_match(&c.destinations, c.effect, target))
                })
        })
    };

    let mut best: Option<(&'static str, String, u32)> = None;
    for (scope, target) in item_targets(item) {
        let count = s.staged.streaks.streak(&item.person, &item.app, &item.tool, &target);
        if count < TRUST_STREAK_THRESHOLD || already_covered(&target) {
            continue;
        }
        let better = match &best {
            None => true,
            Some((b_scope, _, b_count)) => count > *b_count || (count == *b_count && scope == "domain" && *b_scope != "domain"),
        };
        if better {
            best = Some((scope, target, count));
        }
    }

    best.map(|(scope, destination, streak)| {
        json!({
            "scope": scope,
            "destination": destination,
            "streak": streak,
            "suggested_grace_window_secs": DEFAULT_SUGGESTED_GRACE_SECS,
        })
    })
}
