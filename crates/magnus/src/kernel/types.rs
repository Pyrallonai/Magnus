//! Supporting types for `Kernel` (`Capture`, `KillSwitchOn`, `Live`).

use crate::events::Ev;
use std::collections::HashMap;
use std::sync::Mutex;

/// Capture overhead: the cost of writing each step to the log (V6).
#[derive(Default, Clone, serde::Serialize)]
pub struct Capture {
    pub appends: u64,
    pub total_us: u64,
    pub max_us: u64,
    /// The most recent append times, for percentiles.
    #[serde(skip)]
    pub recent: std::collections::VecDeque<u64>,
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// Decision returned by a checked kernel write closure under the writer lock
/// (`Kernel::try_emit_all`).
pub enum CheckedPlan<R, E> {
    /// Emit these `(actor, event)` pairs atomically and return `R`.
    Emit(Vec<(String, Ev)>, R),
    /// Idempotent replay: emit nothing and return the prior receipt `R`.
    Replay(R),
    /// Preconditions failed under the writer lock: emit nothing and return `E`.
    Conflict(E),
}

/// New work refused because the kill switch is on.
#[derive(Debug)]
pub struct KillSwitchOn;

impl std::fmt::Display for KillSwitchOn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The kill switch is on: nothing new starts until the owner releases it.")
    }
}

impl std::error::Error for KillSwitchOn {}

pub(crate) fn notice_event(task: Option<String>, run: Option<String>, person: String, summary: String, details: serde_json::Value) -> (String, Ev) {
    let id = new_id("item");
    (id.clone(), Ev::Item { id, item_kind: "notice".into(), task, run, person, summary, details })
}

/// Model text as it streams, before the reply is appended to the log (K6),
/// and each run's reply so far, so a view that opens mid-reply starts with
/// what was already said.
pub struct Live {
    pub(super) tx: tokio::sync::broadcast::Sender<(String, String)>,
    pub(super) so_far: Mutex<HashMap<String, String>>,
}

impl Live {
    pub fn send(&self, run: &str, text: &str) {
        let mut so_far = self.so_far.lock().unwrap_or_else(|e| e.into_inner());
        so_far.entry(run.to_string()).or_default().push_str(text);
        let _ = self.tx.send((run.to_string(), text.to_string()));
    }

    /// The run's reply is complete (or failed): nothing more streams for it.
    pub fn end(&self, run: &str) {
        self.so_far.lock().unwrap_or_else(|e| e.into_inner()).remove(run);
    }

    /// The run's reply so far and what streams after it, with nothing lost
    /// or repeated between the two.
    pub fn subscribe(&self, run: &str) -> (String, tokio::sync::broadcast::Receiver<(String, String)>) {
        let so_far = self.so_far.lock().unwrap_or_else(|e| e.into_inner());
        (so_far.get(run).cloned().unwrap_or_default(), self.tx.subscribe())
    }
}

/// Idle lock pruning threshold for per-key decision serialization.
const MAX_DECIDE_LOCKS: usize = 512;

/// Per-key async serialization locks replacing one global decision mutex,
/// so unrelated people and domains never contend while concurrent decisions
/// on the same key remain strictly serialized.
#[derive(Default)]
pub(crate) struct DecideLocks(Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>);

impl DecideLocks {
    pub(crate) async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= MAX_DECIDE_LOCKS && !map.contains_key(key) {
                map.retain(|_, v| std::sync::Arc::strong_count(v) > 1);
            }
            map.entry(key.to_string()).or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))).clone()
        };
        m.lock_owned().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn decide_locks_serialize_same_key_and_allow_distinct_keys_concurrently() {
        let locks = Arc::new(DecideLocks::default());
        let g = locks.lock("person:alice").await;

        // Distinct key acquires immediately without waiting for alice's lock.
        let bob = tokio::time::timeout(std::time::Duration::from_millis(200), locks.lock("person:bob")).await;
        assert!(bob.is_ok(), "distinct key blocked on unrelated decide lock");
        drop(bob);

        // Same key waits until alice's lock drops, never overlapping.
        let entered = Arc::new(AtomicUsize::new(0));
        let entered2 = entered.clone();
        let locks2 = locks.clone();
        let waiter = tokio::spawn(async move {
            let _g2 = locks2.lock("person:alice").await;
            entered2.fetch_add(1, Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        assert_eq!(entered.load(Ordering::SeqCst), 0);
        drop(g);
        waiter.await.unwrap();
        assert_eq!(entered.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn decide_locks_prune_idle_entries_at_cap() {
        let locks = DecideLocks::default();
        for i in 0..MAX_DECIDE_LOCKS {
            let _g = locks.lock(&format!("k{i}")).await;
        }
        assert_eq!(locks.0.lock().unwrap().len(), MAX_DECIDE_LOCKS);
        let _g = locks.lock("fresh").await;
        assert_eq!(locks.0.lock().unwrap().len(), 1);
    }
}
