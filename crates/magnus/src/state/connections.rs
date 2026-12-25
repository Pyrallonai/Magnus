//! Projection of `ConnectionChangedV1` keyed by `(owner, connector, slot)`
//! plus per-`(owner, connector)` default-account selector revisions.
//!
//! Keeps monotonic connection generations, nonsecret credential version refs,
//! opaque subject references, grant revisions, and lifecycle state so stale
//! generations, revocations, default-account switches, and crashed sign-ins
//! cannot silently inherit coverage or authorize dispatch.

use crate::events::{ConnectionChangedPayload, ConnectionLifecycle};
use crate::forget::{Erased, Forget};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

/// Key for one connection slot: `(owner, connector, slot)`.
pub type SlotKey = (String, String, String);

/// Key for default-account selection: `(owner, connector)`.
pub type SelectorKey = (String, String);

/// Canonical name for the unslotted primary account.
pub const PRIMARY_SLOT: &str = "primary";

/// Current projected state of one `(owner, connector, slot)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionRecord {
    pub generation: u64,
    pub lifecycle: ConnectionLifecycle,
    pub subject_ref: Option<String>,
    pub credential_version: Option<String>,
    pub grant_revision: u64,
    pub selector_revision: u64,
    pub subject_inherited_ok: bool,
    pub updated_at: DateTime<Utc>,
}

/// Default-selector state for `(owner, connector)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectorState {
    pub revision: u64,
    pub default_slot: Option<String>,
}

#[derive(Default, Debug)]
pub struct Ledger {
    slots: BTreeMap<SlotKey, ConnectionRecord>,
    selectors: BTreeMap<SelectorKey, SelectorState>,
}

impl Ledger {
    pub fn apply(&mut self, p: &ConnectionChangedPayload, at: DateTime<Utc>) {
        let key = (p.owner.clone(), p.connector.clone(), p.slot.clone());
        let sel_key = (p.owner.clone(), p.connector.clone());

        // Enforce monotonicity on replay: an out-of-order lower generation never rolls state back.
        let accept = match self.slots.get(&key) {
            Some(cur) if p.generation < cur.generation => false,
            Some(cur) if p.generation == cur.generation => {
                // Within the same generation allow Pending -> Active, Active -> Active (refresh/selector),
                // or anything -> Disconnected. Never allow Disconnected -> Active/Pending.
                cur.lifecycle != ConnectionLifecycle::Disconnected || p.lifecycle == ConnectionLifecycle::Disconnected
            }
            _ => true,
        };
        if accept {
            self.slots.insert(
                key,
                ConnectionRecord {
                    generation: p.generation,
                    lifecycle: p.lifecycle,
                    subject_ref: p.subject_ref.clone(),
                    credential_version: p.credential_version.clone(),
                    grant_revision: p.grant_revision,
                    selector_revision: p.selector_revision,
                    subject_inherited_ok: p.subject_inherited_ok,
                    updated_at: at,
                },
            );
        }

        let preferred = {
            let sel = self.selectors.entry(sel_key.clone()).or_default();
            if p.selector_revision > sel.revision {
                sel.revision = p.selector_revision;
                if p.default_slot.is_some() {
                    sel.default_slot = p.default_slot.clone();
                }
            } else if p.selector_revision == sel.revision && p.default_slot.is_some() {
                sel.default_slot = p.default_slot.clone();
            }
            sel.default_slot.clone()
        };
        // Recompute default slot if the current default disconnected or disappeared.
        let recomputed = self.compute_default(&p.owner, &p.connector, preferred.as_deref());
        if let Some(sel) = self.selectors.get_mut(&sel_key) {
            sel.default_slot = recomputed;
        }
    }

    /// Current record for `(owner, connector, slot)`, if any.
    pub fn get(&self, owner: &str, connector: &str, slot: &str) -> Option<&ConnectionRecord> {
        self.slots.get(&(owner.to_string(), connector.to_string(), slot.to_string()))
    }

    /// Monotonically increasing next generation for `(owner, connector, slot)`.
    pub fn next_generation(&self, owner: &str, connector: &str, slot: &str) -> u64 {
        self.get(owner, connector, slot).map_or(1, |r| r.generation.saturating_add(1))
    }

    /// Current grant revision for `(owner, connector, slot)`.
    pub fn grant_revision(&self, owner: &str, connector: &str, slot: &str) -> u64 {
        self.get(owner, connector, slot).map_or(0, |r| r.grant_revision)
    }

    /// Current selector revision for `(owner, connector)`.
    pub fn selector_revision(&self, owner: &str, connector: &str) -> u64 {
        self.selectors.get(&(owner.to_string(), connector.to_string())).map_or(0, |s| s.revision)
    }

    /// Current projected default slot for `(owner, connector)`.
    pub fn default_slot(&self, owner: &str, connector: &str) -> Option<&str> {
        self.selectors.get(&(owner.to_string(), connector.to_string())).and_then(|s| s.default_slot.as_deref())
    }

    /// Whether `generation` is currently Active for `(owner, connector, slot)`.
    pub fn is_active_generation(&self, owner: &str, connector: &str, slot: &str, generation: u64) -> bool {
        self.get(owner, connector, slot).is_some_and(|r| r.lifecycle == ConnectionLifecycle::Active && r.generation == generation)
    }

    /// Whether verification/dispatch must hold for `(owner, connector, slot)` because
    /// the slot is pending activation or disconnected.
    pub fn is_held(&self, owner: &str, connector: &str, slot: &str) -> bool {
        self.get(owner, connector, slot).is_some_and(|r| r.lifecycle != ConnectionLifecycle::Active)
    }

    /// All currently `Pending` slots (for crash reconciliation on boot).
    pub fn pending_slots(&self) -> Vec<(&str, &str, &str, &ConnectionRecord)> {
        self.slots.iter().filter(|(_, r)| r.lifecycle == ConnectionLifecycle::Pending).map(|((o, c, s), r)| (o.as_str(), c.as_str(), s.as_str(), r)).collect()
    }

    /// Active slots for `(owner, connector)`, sorted with `"primary"` first.
    pub fn active_slots(&self, owner: &str, connector: &str) -> Vec<String> {
        let mut out: Vec<String> =
            self.slots.iter().filter(|((o, c, _), r)| o == owner && c == connector && r.lifecycle == ConnectionLifecycle::Active).map(|((_, _, s), _)| s.clone()).collect();
        out.sort_by(|a, b| (a != PRIMARY_SLOT, a.as_str()).cmp(&(b != PRIMARY_SLOT, b.as_str())));
        out
    }

    /// Determine what default slot `(owner, connector)` would resolve to given an optional explicit preference.
    pub fn compute_default(&self, owner: &str, connector: &str, preferred: Option<&str>) -> Option<String> {
        let active = self.active_slots(owner, connector);
        if let Some(pref) = preferred {
            if active.iter().any(|s| s == pref) {
                return Some(pref.to_string());
            }
        }
        match active.as_slice() {
            [only] => Some(only.clone()),
            [first, ..] if first == PRIMARY_SLOT => Some(first.clone()),
            _ => None,
        }
    }
}

impl Forget for Ledger {
    fn forget(&mut self, who: &Erased) {
        self.slots.retain(|(owner, _, _), _| !who.is(owner));
        self.selectors.retain(|(owner, _), _| !who.is(owner));
    }
}
