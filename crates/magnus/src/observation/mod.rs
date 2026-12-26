//! Kernel-owned observation subsystem (Revision 2 §2.0, §2.1).
//!
//! Only this subsystem publishes `FeedAdvancedV1`. Connectors supply
//! authenticated source facts over internal `io.magnus/observe`; no model
//! call, keyword list, priority score, or importance judgment belongs here.

pub mod binding;
pub mod coverage;
mod ingest_tx;
pub mod protocol;
pub mod sync;

pub use binding::{canonical_scope_digest, definition_revision, FeedKey};
pub use coverage::{effective_predicates, page_satisfies_strict_absence, Predicate};
pub use protocol::{cursor_ref, ChangeV1, CoverageGap, ObservationPageV1, ObserveV1};
pub use sync::{CommitReceipt, FeedState, Ledger, SyncConflict, MAX_OBSERVE_PAGES_PER_ROUND};

#[cfg(test)]
mod tests;
