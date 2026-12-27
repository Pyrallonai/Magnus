//! Versioned event payloads for connection generations and kernel-owned
//! observation feeds (Revision 2 §2.0, §2.1).
//!
//! Provider identifiers, account labels, raw cursors, and validated change
//! payloads live in `public.content` (owner-scoped erasable storage) and carry
//! `#[serde(default)]` so stripped events always replay cleanly.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn schema_v1() -> u32 {
    1
}

/// Lifecycle state of one `(owner, connector, slot)` connection generation.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionLifecycle {
    /// Generation allocated under the checked writer before vault I/O completes.
    /// Former generations are immediately invalidated; verification holds while pending.
    Pending,
    /// Generation confirmed against the vault and active for observation/dispatch.
    Active,
    /// Tombstone committed before credential cleanup; invalidates active claims immediately.
    Disconnected,
}

/// `ConnectionChangedV1`: monotonic connection generation and credential version
/// per `(owner, connector, slot)`, plus per-`(owner, connector)` default-account
/// `selector_revision`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConnectionChangedPayload {
    #[serde(default = "schema_v1")]
    pub v: u32,
    pub owner: String,
    pub connector: String,
    pub slot: String,
    pub generation: u64,
    pub lifecycle: ConnectionLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_version: Option<String>,
    #[serde(default)]
    pub grant_revision: u64,
    #[serde(default)]
    pub selector_revision: u64,
    /// True only when the provider supplied a stable immutable subject (including tenant).
    /// When false, each authorization gets a unique connection identity and inherits no coverage.
    #[serde(default)]
    pub subject_inherited_ok: bool,
    /// Optional explicit default-slot override recorded when the default selector changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_slot: Option<String>,
    /// Erasable provider subject identifier (stored in `public.content`).
    #[serde(default)]
    pub provider_subject: Option<String>,
    /// Erasable human-readable account label (stored in `public.content`).
    #[serde(default)]
    pub account_label: Option<String>,
}

/// `FeedAdvancedV1`: committed advance of one kernel-owned observation feed binding.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FeedAdvancedPayload {
    #[serde(default = "schema_v1")]
    pub v: u32,
    pub owner: String,
    pub connector: String,
    pub slot: String,
    pub source_id: String,
    pub binding_id: String,
    pub connection_generation: u64,
    pub definition_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_cursor_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resulting_cursor_ref: Option<String>,
    pub round_id: String,
    pub observed_start: DateTime<Utc>,
    pub observed_finish: DateTime<Utc>,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub gaps: Vec<String>,
    #[serde(default)]
    pub change_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_sequence: Option<String>,
    /// Whether this committed page satisfied `observation::coverage::page_satisfies_strict_absence`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_absence_ok: Option<bool>,
    /// Provider-reported completeness basis (`history_replay_complete`, `eventual_delta`, `incomplete`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness_basis: Option<String>,
    /// Erasable provider cursor / historyId / deltaLink (stored in `public.content`).
    #[serde(default)]
    pub cursor_secret: Option<String>,
    /// Erasable resumable pagination token for incomplete multi-slice syncs (stored in `public.content`).
    #[serde(default)]
    pub continuation_ref: Option<String>,
    /// Erasable validated change records from this page/round (stored in `public.content`).
    #[serde(default)]
    pub changes: Vec<Value>,
}
