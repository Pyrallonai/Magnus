//! Human draft edit observation boundary (Revision 2 §1).
//!
//! Coded heuristics that turned editing patterns (greetings, sign-offs,
//! conciseness, em-dashes, bullets, Cc additions) into candidate personal
//! preferences (`FactNoticed`) are removed: code never invents interpretations
//! of human edits. Raw edit evidence remains preserved in the event log under
//! existing privacy and erasure rules.

use crate::kernel::Kernel;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// Retains raw edited handle IDs per person (erased on `forget`) without
/// inferring coded style or preference rules.
#[derive(Default)]
pub struct Tracker {
    seen: Mutex<BTreeMap<String, BTreeSet<String>>>,
}

impl Tracker {
    pub fn record_handle(&self, person: &str, handle: &str) {
        if let Ok(mut guard) = self.seen.lock() {
            guard.entry(person.to_string()).or_default().insert(handle.to_string());
        }
    }

    pub fn forget(&self, person: &str) {
        if let Ok(mut guard) = self.seen.lock() {
            guard.remove(person);
        }
    }
}

impl Kernel {
    /// Observe a human edit on a staged draft or pending approval without
    /// emitting coded preference guesses.
    pub(crate) async fn observe_edit(&self, person: &str, _run: &str, handle: &str, _label: &str, _before: &Value, _after: &Value) {
        self.edits_teach.record_handle(person, handle);
    }
}

#[cfg(test)]
#[path = "edits_teach_tests.rs"]
mod tests;
