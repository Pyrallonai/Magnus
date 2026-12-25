//! Single Rust definition of the internal observation wire contract
//! (`ObserveV1`, `ObservationPageV1`, `ChangeV1`, `CoverageGap`, Revision 2 §2.0).
//!
//! Shared between the kernel (`magnus`) and brokered connector servers
//! (`magnus-google-workspace`, `magnus-microsoft-365`) with zero extra crate
//! dependencies so `/init` musl binaries stay small and `Cargo.lock` unchanged.
//!
//! Observation RPCs use the internal JSON-RPC method [`OBSERVE_METHOD`] and
//! never appear in `tools/list` or `tools/call`.

use serde_json::{json, Value};

/// Internal JSON-RPC method for kernel-driven feed observation.
/// Strictly excluded from MCP `tools/list` and `tools/call`.
pub const OBSERVE_METHOD: &str = "io.magnus/observe";

/// Supported observation protocol version.
pub const PROTOCOL_V1: &str = "v1";

/// Native Gmail history-replay observation adapter.
pub const ADAPTER_GMAIL_HISTORY_V1: &str = "gmail_history_v1";

/// Native Microsoft Graph per-folder message delta observation adapter.
pub const ADAPTER_GRAPH_MESSAGES_DELTA_V1: &str = "graph_messages_delta_v1";

/// Request sent by the kernel to a brokered connector over [`OBSERVE_METHOD`].
#[derive(Clone, Debug, PartialEq)]
pub struct ObserveV1 {
    pub protocol_version: String,
    pub adapter_kind: String,
    /// `"seed"`, `"incremental"`, or `"verify"`.
    pub mode: String,
    pub source_id: String,
    pub feed_ref: String,
    pub connection_generation: u64,
    pub definition_revision: String,
    pub resource_selector: Value,
    pub expected_checkpoint: Option<String>,
    pub page_ref: Option<String>,
    pub target_interval: Option<Value>,
    pub verification_ref: Option<String>,
}

impl ObserveV1 {
    pub fn to_value(&self) -> Value {
        json!({
            "protocol_version": self.protocol_version,
            "adapter_kind": self.adapter_kind,
            "mode": self.mode,
            "source_id": self.source_id,
            "feed_ref": self.feed_ref,
            "connection_generation": self.connection_generation,
            "definition_revision": self.definition_revision,
            "resource_selector": self.resource_selector,
            "expected_checkpoint": self.expected_checkpoint,
            "page_ref": self.page_ref,
            "target_interval": self.target_interval,
            "verification_ref": self.verification_ref,
        })
    }

    pub fn from_value(v: &Value) -> Result<Self, String> {
        let str_req = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| format!("observe request missing {k}"));
        let protocol_version = str_req("protocol_version")?;
        if protocol_version != PROTOCOL_V1 {
            return Err(format!("unsupported observe protocol_version {protocol_version:?}"));
        }
        Ok(Self {
            protocol_version,
            adapter_kind: str_req("adapter_kind")?,
            mode: str_req("mode")?,
            source_id: str_req("source_id")?,
            feed_ref: str_req("feed_ref")?,
            connection_generation: v["connection_generation"].as_u64().ok_or_else(|| "observe request missing connection_generation".to_string())?,
            definition_revision: str_req("definition_revision")?,
            resource_selector: v.get("resource_selector").cloned().unwrap_or_else(|| json!({})),
            expected_checkpoint: v["expected_checkpoint"].as_str().filter(|s| !s.is_empty()).map(String::from),
            page_ref: v["page_ref"].as_str().filter(|s| !s.is_empty()).map(String::from),
            target_interval: v.get("target_interval").filter(|x| !x.is_null()).cloned(),
            verification_ref: v["verification_ref"].as_str().filter(|s| !s.is_empty()).map(String::from),
        })
    }
}

/// One normalized source item change returned by a native observation adapter.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangeV1 {
    pub object_id: String,
    pub revision: String,
    /// `"created"`, `"updated"`, `"moved"`, or `"removed"`.
    pub change_kind: String,
    pub thread_id: Option<String>,
    pub internet_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// `"inbound"`, `"outbound"`, `"draft"`, or `"unknown"`.
    pub direction: String,
    pub from: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub reply_to: Vec<String>,
    pub received_at: Option<String>,
    /// `"millisecond"`, `"second"`, `"ambiguous_import"`, or `"unknown"`.
    pub timing_precision: String,
    pub folder_or_labels: Vec<String>,
    pub subject: Option<String>,
    pub snippet: Option<String>,
    pub is_draft: bool,
}

impl ChangeV1 {
    pub fn to_value(&self) -> Value {
        json!({
            "object_id": self.object_id,
            "revision": self.revision,
            "change_kind": self.change_kind,
            "thread_id": self.thread_id,
            "internet_message_id": self.internet_message_id,
            "in_reply_to": self.in_reply_to,
            "references": self.references,
            "direction": self.direction,
            "from": self.from,
            "to": self.to,
            "cc": self.cc,
            "reply_to": self.reply_to,
            "received_at": self.received_at,
            "timing_precision": self.timing_precision,
            "folder_or_labels": self.folder_or_labels,
            "subject": self.subject,
            "snippet": self.snippet,
            "is_draft": self.is_draft,
        })
    }

    pub fn from_value(v: &Value) -> Result<Self, String> {
        let str_req = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| format!("change missing {k}"));
        let str_opt = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        let str_vec = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        Ok(Self {
            object_id: str_req("object_id")?,
            revision: str_req("revision")?,
            change_kind: str_req("change_kind")?,
            thread_id: str_opt("thread_id"),
            internet_message_id: str_opt("internet_message_id"),
            in_reply_to: str_opt("in_reply_to"),
            references: str_vec("references"),
            direction: str_opt("direction").unwrap_or_else(|| "unknown".into()),
            from: str_opt("from"),
            to: str_vec("to"),
            cc: str_vec("cc"),
            reply_to: str_vec("reply_to"),
            received_at: str_opt("received_at"),
            timing_precision: str_opt("timing_precision").unwrap_or_else(|| "unknown".into()),
            folder_or_labels: str_vec("folder_or_labels"),
            subject: str_opt("subject"),
            snippet: str_opt("snippet"),
            is_draft: v["is_draft"].as_bool().unwrap_or(false),
        })
    }
}

/// Typed coverage gap recorded when synchronization cannot establish complete absence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageGap {
    pub kind: String,
    pub detail: String,
    pub transient: bool,
}

impl CoverageGap {
    pub fn new(kind: impl Into<String>, detail: impl Into<String>, transient: bool) -> Self {
        Self { kind: kind.into(), detail: detail.into(), transient }
    }

    pub fn to_value(&self) -> Value {
        json!({ "kind": self.kind, "detail": self.detail, "transient": self.transient })
    }

    pub fn from_value(v: &Value) -> Result<Self, String> {
        let kind = v["kind"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| "gap missing kind".to_string())?.to_string();
        let detail = v["detail"].as_str().unwrap_or_default().to_string();
        let transient = v["transient"].as_bool().unwrap_or(false);
        Ok(Self { kind, detail, transient })
    }
}

/// One page of observation facts returned by a brokered connector server.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationPageV1 {
    pub feed_ref: String,
    pub adapter_kind: String,
    pub observed_start: String,
    pub observed_finish: String,
    pub changes: Vec<ChangeV1>,
    pub continuation_ref: Option<String>,
    pub terminal_cursor_ref: Option<String>,
    pub gaps: Vec<CoverageGap>,
    pub complete: bool,
    /// `"discovery_only"`, `"eventual_delta"`, `"history_replay_complete"`, or `"incomplete"`.
    pub completeness_basis: String,
    pub provider_sequence: Option<String>,
}

impl ObservationPageV1 {
    pub fn to_value(&self) -> Value {
        json!({
            "feed_ref": self.feed_ref,
            "adapter_kind": self.adapter_kind,
            "observed_start": self.observed_start,
            "observed_finish": self.observed_finish,
            "changes": self.changes.iter().map(ChangeV1::to_value).collect::<Vec<_>>(),
            "continuation_ref": self.continuation_ref,
            "terminal_cursor_ref": self.terminal_cursor_ref,
            "gaps": self.gaps.iter().map(CoverageGap::to_value).collect::<Vec<_>>(),
            "complete": self.complete,
            "completeness_basis": self.completeness_basis,
            "provider_sequence": self.provider_sequence,
        })
    }

    pub fn from_value(v: &Value) -> Result<Self, String> {
        let str_req = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| format!("observation page missing {k}"));
        let str_opt = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        let mut changes = Vec::new();
        for c in v["changes"].as_array().into_iter().flatten() {
            changes.push(ChangeV1::from_value(c)?);
        }
        let mut gaps = Vec::new();
        for g in v["gaps"].as_array().into_iter().flatten() {
            gaps.push(CoverageGap::from_value(g)?);
        }
        Ok(Self {
            feed_ref: str_req("feed_ref")?,
            adapter_kind: str_req("adapter_kind")?,
            observed_start: str_opt("observed_start").unwrap_or_default(),
            observed_finish: str_opt("observed_finish").unwrap_or_default(),
            changes,
            continuation_ref: str_opt("continuation_ref"),
            terminal_cursor_ref: str_opt("terminal_cursor_ref"),
            gaps,
            complete: v["complete"].as_bool().unwrap_or(false),
            completeness_basis: str_opt("completeness_basis").unwrap_or_else(|| "incomplete".into()),
            provider_sequence: str_opt("provider_sequence"),
        })
    }
}
