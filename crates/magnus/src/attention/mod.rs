//! Durable delivery, wait indexing, lease recovery, and ordered attention
//! scheduling (Revision 2 §2.1–§2.4).
//!
//! Only operational records and committed evidence references survive restart.
//! The ordered due index (`DueIndex`) is a rebuildable projection updated on
//! committed changes. No component here assigns business importance, urgency,
//! or priority labels to observations.

mod dispatch;
pub(crate) mod ingest;
pub(crate) mod runtime;
mod state;
#[cfg(test)]
mod tests;

pub use dispatch::{DueEntry, DueIndex, DueKind};
pub(crate) use runtime::DeliveryClaim;
pub use state::{DeliveryItem, DeliveryState, InitiativeState, Ledger, WaitRecord};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn schema_v1() -> u32 {
    1
}

/// Explicit typed destination of a durable delivery link (Change 6 / R17).
/// New batches always populate this field; historical events with `target: None`
/// continue to decode and fall back cleanly during replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeliveryTarget {
    Ambient { audience: String },
    Reply { objective_id: String, wait_id: String, wait_generation: u64 },
}

/// One durable link tying an observed source revision to a waiting target
/// (or an ambient delivery slot). Supports full many-to-many matching:
/// one message may match multiple targets and multiple messages may match one target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryLink {
    pub link_id: String,
    pub source_id: String,
    pub source_revision: String,
    pub target_id: String,
    pub wait_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<DeliveryTarget>,
}

/// Lifecycle transition of a delivery lease (Revision 2 §2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    Claimed,
    Responded,
    Abandoned,
    Closed,
}

/// Tagged event family for durable delivery and attention scheduling (`Ev::Attention`).
/// Erasable content fields (`selector`, `source_refs`) carry `#[serde(default)]`
/// and are registered in `events_content.rs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    /// `WaitChangedV1`: register, update, or cancel a durable wait on an objective.
    WaitChanged {
        #[serde(default = "schema_v1")]
        v: u32,
        owner: String,
        objective_id: String,
        objective_revision: u64,
        wait_id: String,
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_app: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        due_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<DateTime<Utc>>,
        active: bool,
        /// Erasable wait selector payload (stored in `public.content`).
        #[serde(default)]
        selector: Option<Value>,
    },
    /// `DeliveryBatchV1`: persist matched links and/or ambient arrivals atomically
    /// with a feed advance so deferred items survive subsequent empty provider pages.
    DeliveryBatch {
        #[serde(default = "schema_v1")]
        v: u32,
        batch_id: String,
        owner: String,
        audience: String,
        binding_id: String,
        cause: String,
        eligible_at: DateTime<Utc>,
        #[serde(default)]
        links: Vec<DeliveryLink>,
        #[serde(default)]
        ambient_count: u64,
        /// Erasable source references captured in this batch (stored in `public.content`).
        #[serde(default)]
        source_refs: Vec<String>,
    },
    /// `DeliveryLeaseV1`: reserve and fence one or more pending links for execution.
    DeliveryLease {
        #[serde(default = "schema_v1")]
        v: u32,
        claim_id: String,
        owner: String,
        generation: u64,
        attempt: u32,
        #[serde(default)]
        link_ids: Vec<String>,
        expires_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        state: LeaseState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// `DeliverySettledV1`: settle covered links and release uncovered remainder
    /// atomically. Settling a delivery never resolves the underlying objective.
    DeliverySettled {
        #[serde(default = "schema_v1")]
        v: u32,
        claim_id: String,
        owner: String,
        generation: u64,
        #[serde(default)]
        covered_link_ids: Vec<String>,
        #[serde(default)]
        uncovered_link_ids: Vec<String>,
        receipt_kind: String,
    },
    /// `InitiativeUpdatedV1`: durable per-owner initiative backoff state surviving restarts (Change 6 / R20).
    InitiativeUpdated {
        #[serde(default = "schema_v1")]
        v: u32,
        owner: String,
        consecutive_empty_yields: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_yield_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_eligible_at: Option<DateTime<Utc>>,
    },
}

impl Change {
    /// Owner person id for erasable `public.content` attribution.
    pub fn owner(&self) -> &str {
        match self {
            Self::WaitChanged { owner, .. }
            | Self::DeliveryBatch { owner, .. }
            | Self::DeliveryLease { owner, .. }
            | Self::DeliverySettled { owner, .. }
            | Self::InitiativeUpdated { owner, .. } => owner,
        }
    }
}
