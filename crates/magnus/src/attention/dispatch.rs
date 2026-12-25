//! Rebuildable ordered due index keyed by `(eligible_at, owner, kind, target, generation)`
//! (Revision 2 §2.3). Replaces repeated full scans of people, watches, and open work.

use chrono::{DateTime, Utc};
use std::collections::BTreeSet;

/// Operational class of a due attention item. Ordering is deterministic and
/// reflects operational contract (registered dependencies before ambient/initiative),
/// never developer-assigned content importance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DueKind {
    RegisteredReply,
    WaitDue,
    AmbientBatch,
    Initiative,
    Poll,
}

/// One entry in the ordered due index.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DueEntry {
    pub eligible_at: DateTime<Utc>,
    pub owner: String,
    pub kind: DueKind,
    pub target: String,
    pub generation: u64,
}

/// Ordered index of eligible work. Rebuilt cleanly from `attention::Ledger` on
/// restart and updated incrementally on committed events.
#[derive(Clone, Debug, Default)]
pub struct DueIndex {
    entries: BTreeSet<DueEntry>,
}

impl DueIndex {
    pub fn insert(&mut self, entry: DueEntry) {
        self.entries.insert(entry);
    }

    pub fn remove_target(&mut self, owner: &str, kind: DueKind, target: &str) {
        self.entries.retain(|e| !(e.owner == owner && e.kind == kind && e.target == target));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Earliest scheduled eligibility instant across all queued entries.
    pub fn next_wake_at(&self) -> Option<DateTime<Utc>> {
        self.entries.iter().next().map(|e| e.eligible_at)
    }

    /// Peek at all entries eligible at or before `now` in deterministic index order.
    pub fn due_at(&self, now: DateTime<Utc>) -> Vec<DueEntry> {
        self.entries.iter().take_while(|e| e.eligible_at <= now).cloned().collect()
    }

    /// Pop the single earliest entry eligible at or before `now`.
    pub fn pop_due(&mut self, now: DateTime<Utc>) -> Option<DueEntry> {
        let first = self.entries.iter().next()?.clone();
        if first.eligible_at <= now {
            self.entries.remove(&first);
            Some(first)
        } else {
            None
        }
    }
}
