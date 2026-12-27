//! Conditional send coverage evaluation, reservation/dispatch contracts,
//! and conditional card command types (Revision 2 §1.1–§1.3).

use crate::observation::{effective_predicates, Predicate};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Default retry delay (seconds) when a transient verification gap occurs.
pub const TRANSIENT_VERIFY_RETRY_SECS: i64 = 120;

/// Machine-readable cause why a conditional send predicate cannot be satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    FailedRead,
    AmbiguousScope,
    WrongAccount,
    IncompleteRange,
    UnparsedItem,
    PendingMatch,
    StaleGeneration,
    Revoked,
    UnverifiableCutoff,
    Expired,
    HistoryLost,
    ProviderLag,
    UnsupportedPredicate,
    ConnectionPending,
}

impl UnknownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FailedRead => "failed_read",
            Self::AmbiguousScope => "ambiguous_scope",
            Self::WrongAccount => "wrong_account",
            Self::IncompleteRange => "incomplete_range",
            Self::UnparsedItem => "unparsed_item",
            Self::PendingMatch => "pending_match",
            Self::StaleGeneration => "stale_generation",
            Self::Revoked => "revoked",
            Self::UnverifiableCutoff => "unverifiable_cutoff",
            Self::Expired => "expired",
            Self::HistoryLost => "history_lost",
            Self::ProviderLag => "provider_lag",
            Self::UnsupportedPredicate => "unsupported_predicate",
            Self::ConnectionPending => "connection_pending",
        }
    }

    /// Distinguish transient retryable conditions from terminal holds.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::FailedRead | Self::IncompleteRange | Self::PendingMatch | Self::ProviderLag | Self::ConnectionPending)
    }

    pub fn from_gap_kind(kind: &str) -> Self {
        match kind {
            "history_lost" => Self::HistoryLost,
            "provider_lag" => Self::ProviderLag,
            "incomplete_range" | "deletion_gap" => Self::IncompleteRange,
            "unparsed_item" | "foreign_link" => Self::UnparsedItem,
            "import_ambiguity" => Self::UnverifiableCutoff,
            "revoked" => Self::Revoked,
            "stale_generation" => Self::StaleGeneration,
            "connection_pending" => Self::ConnectionPending,
            "failed_read" => Self::FailedRead,
            _ => Self::UnsupportedPredicate,
        }
    }
}

/// Approved cutoff semantics preserved verbatim at staging time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CutoffRule {
    /// Fixed UTC instant derived from approved local time and time zone.
    FixedAt { at: DateTime<Utc> },
    /// Atomic exclusion through the instant of send; requires remote conditional op.
    BeforeDispatch,
}

/// One connector/account feed bound when a conditional send is staged or approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundSource {
    pub connector: String,
    pub slot: String,
    pub connection_generation: u64,
    pub subject_ref: String,
    pub source_id: String,
    pub binding_id: String,
    pub selector_revision: u64,
    pub adapter_kind: String,
    #[serde(default)]
    pub advertised_predicates: Vec<String>,
}

/// `ReplyConditionV1`: immutable condition bound to a staged item and revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyConditionV1 {
    pub staged_id: String,
    pub approval_revision: u64,
    pub owner: String,
    pub bound_sources: Vec<BoundSource>,
    pub start_at: DateTime<Utc>,
    pub cutoff: CutoffRule,
    pub time_zone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default)]
    pub participants: Vec<String>,
    pub expected_direction: String,
    #[serde(default)]
    pub linked_wait_generations: Vec<(String, u64)>,
    pub payload_digest: String,
    pub destination_digest: String,
}

/// `CoverageProofV1`: proof that one bound source covered the approved interval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageProofV1 {
    pub binding_id: String,
    pub cursor_ref: String,
    pub covered_start: DateTime<Utc>,
    pub covered_finish: DateTime<Utc>,
    pub read_start: DateTime<Utc>,
    pub read_finish: DateTime<Utc>,
    pub page_complete: bool,
    pub matching_high_water_seq: i64,
    pub plan_generation: u64,
    pub evidence_ref: String,
}

/// Snapshot of one bound source supplied to [`evaluate`].
#[derive(Clone, Debug)]
pub struct SourceObservation {
    pub binding_id: String,
    pub connection_active: bool,
    pub connection_pending: bool,
    pub connection_generation: Option<u64>,
    pub has_active_grant: bool,
    pub active_gaps: Vec<String>,
    pub last_read_start: Option<DateTime<Utc>>,
    pub last_read_finish: Option<DateTime<Utc>>,
    pub cursor_ref: Option<String>,
    pub matching_high_water_seq: i64,
    pub latest_page_strict_ok: bool,
}

/// Positive in-scope qualifying reply observed on any bound source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositiveReply {
    pub source_ref: String,
    pub at: DateTime<Utc>,
}

/// Input snapshot passed to [`evaluate`].
#[derive(Clone, Debug)]
pub struct ConditionSnapshot {
    pub positive_reply: Option<PositiveReply>,
    pub sources: Vec<SourceObservation>,
    pub deadline_at: DateTime<Utc>,
    pub expired_authority: bool,
    pub matching_pending: bool,
    pub remote_conditional_send_supported: bool,
}

/// Result of [`evaluate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionDecision {
    Satisfied(Vec<CoverageProofV1>),
    Replied { source_ref: String, at: DateTime<Utc> },
    Unknown { reason: UnknownReason, retry_at: Option<DateTime<Utc>> },
}

/// Evaluate a bound [`ReplyConditionV1`] against a point-in-time snapshot.
///
/// Rules (Revision 2 §1.1–§1.2):
/// - A qualifying positive reply wins immediately even if another bound source
///   is unavailable or incomplete.
/// - `BeforeDispatch` never weakens to local locking; without a remote
///   conditional send operation it returns `Unknown(UnsupportedPredicate)`.
/// - Every bound source must have an active matching generation, active grant,
///   certified `StrictNegativeAbsence` predicate, zero gaps, completed matching,
///   and an authoritative read initiated at or after a fixed cutoff.
pub fn evaluate(cond: &ReplyConditionV1, snap: &ConditionSnapshot, now: DateTime<Utc>) -> ConditionDecision {
    if let Some(ref reply) = snap.positive_reply {
        return ConditionDecision::Replied { source_ref: reply.source_ref.clone(), at: reply.at };
    }
    if snap.expired_authority {
        return ConditionDecision::Unknown { reason: UnknownReason::Expired, retry_at: None };
    }
    if cond.bound_sources.is_empty() {
        return ConditionDecision::Unknown { reason: UnknownReason::AmbiguousScope, retry_at: None };
    }
    if snap.matching_pending {
        return ConditionDecision::Unknown { reason: UnknownReason::PendingMatch, retry_at: Some(now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS)) };
    }
    let fixed_cutoff = match cond.cutoff {
        CutoffRule::FixedAt { at } => at,
        CutoffRule::BeforeDispatch => {
            if !snap.remote_conditional_send_supported {
                return ConditionDecision::Unknown { reason: UnknownReason::UnsupportedPredicate, retry_at: None };
            }
            now
        }
    };
    if now < fixed_cutoff {
        return ConditionDecision::Unknown { reason: UnknownReason::UnverifiableCutoff, retry_at: Some(fixed_cutoff) };
    }
    if now >= snap.deadline_at {
        return ConditionDecision::Unknown { reason: UnknownReason::Expired, retry_at: None };
    }

    let mut proofs = Vec::with_capacity(cond.bound_sources.len());
    for bound in &cond.bound_sources {
        let Some(obs) = snap.sources.iter().find(|s| s.binding_id == bound.binding_id) else {
            return ConditionDecision::Unknown { reason: UnknownReason::WrongAccount, retry_at: None };
        };
        if obs.connection_pending {
            return ConditionDecision::Unknown { reason: UnknownReason::ConnectionPending, retry_at: Some(now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS)) };
        }
        if !obs.connection_active {
            return ConditionDecision::Unknown { reason: UnknownReason::Revoked, retry_at: None };
        }
        if obs.connection_generation != Some(bound.connection_generation) {
            return ConditionDecision::Unknown { reason: UnknownReason::StaleGeneration, retry_at: None };
        }
        let preds = effective_predicates(&bound.adapter_kind, &bound.advertised_predicates, obs.has_active_grant);
        if !preds.contains(&Predicate::StrictNegativeAbsence) {
            return ConditionDecision::Unknown { reason: UnknownReason::UnsupportedPredicate, retry_at: None };
        }
        if let Some(gap) = obs.active_gaps.first() {
            let reason = UnknownReason::from_gap_kind(gap);
            let retry = reason.is_transient().then(|| now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS));
            return ConditionDecision::Unknown { reason, retry_at: retry };
        }
        let (Some(read_start), Some(read_finish), Some(ref cur)) = (obs.last_read_start, obs.last_read_finish, &obs.cursor_ref) else {
            return ConditionDecision::Unknown { reason: UnknownReason::FailedRead, retry_at: Some(now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS)) };
        };
        if read_start < fixed_cutoff {
            return ConditionDecision::Unknown { reason: UnknownReason::UnverifiableCutoff, retry_at: Some(now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS)) };
        }
        if !obs.latest_page_strict_ok {
            return ConditionDecision::Unknown { reason: UnknownReason::IncompleteRange, retry_at: Some(now + Duration::seconds(TRANSIENT_VERIFY_RETRY_SECS)) };
        }
        proofs.push(CoverageProofV1 {
            binding_id: bound.binding_id.clone(),
            cursor_ref: cur.clone(),
            covered_start: cond.start_at,
            covered_finish: read_finish,
            read_start,
            read_finish,
            page_complete: true,
            matching_high_water_seq: obs.matching_high_water_seq,
            plan_generation: cond.approval_revision,
            evidence_ref: format!("ev_{}", &cur[..cur.len().min(16)]),
        });
    }
    ConditionDecision::Satisfied(proofs)
}

/// Active one-use reservation authorizing a single bounded dispatch without
/// placing a general `Ev::Approval` into the approval pool (Revision 2 §1.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectReservation {
    pub reservation_id: String,
    pub operation_id: String,
    pub generation: u64,
    pub approval_revision: u64,
    pub by: String,
    pub reserved_at: DateTime<Utc>,
    #[serde(default)]
    pub unconditional: bool,
    #[serde(default)]
    pub consumed: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    /// Earliest UTC instant this reservation may dispatch (set for standing-mandate grace windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_at: Option<DateTime<Utc>>,
    /// Standing mandate rule ID that authorized this grace-window reservation (rechecked at dispatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mandate_rule_id: Option<String>,
}

/// Persisted dispatch attempt linking a reservation to its `Ev::Intent` key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAttempt {
    pub reservation_id: String,
    pub operation_id: String,
    pub attempt_generation: u64,
    pub intent_key: String,
    pub at: DateTime<Utc>,
}

/// Idempotent receipt stored per `command_id` on `POST /v1/staged/{id}/condition`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandReceipt {
    pub request_digest: String,
    pub receipt: Value,
}

/// Operations accepted by `POST /v1/staged/{id}/condition`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionOp {
    Approve,
    RenewVerification,
    AuthorizeUnconditional,
    Cancel,
}

/// Request body for `POST /v1/staged/{id}/condition`.
#[derive(Clone, Debug, Deserialize)]
pub struct ConditionCommandBody {
    pub command_id: String,
    pub expected_revision: u64,
    pub operation: ConditionOp,
}

/// Deterministic digest binding a `command_id` to its exact command payload.
pub fn command_digest(staged_id: &str, expected_revision: u64, op: ConditionOp) -> String {
    let op_str = match op {
        ConditionOp::Approve => "approve",
        ConditionOp::RenewVerification => "renew_verification",
        ConditionOp::AuthorizeUnconditional => "authorize_unconditional",
        ConditionOp::Cancel => "cancel",
    };
    let raw = format!("v1|{staged_id}|{expected_revision}|{op_str}");
    format!("cmd_{}", &hex::encode(Sha256::digest(raw.as_bytes()))[..24])
}

#[cfg(test)]
#[path = "condition_tests.rs"]
mod tests;
