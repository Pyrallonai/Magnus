//! Observation capability matrix and negative-proof guardrails (Revision 2 §1.2, §2.0).
//!
//! Neither `gmail_history_v1` nor `graph_messages_delta_v1` starts certified for
//! strict negative absence proofs. Complete deltas alone never certify strict
//! absence; gaps, ambiguous import timing, and eventual synchronization always
//! keep strict negative absence unverified.

use super::protocol::{ObservationPageV1, ADAPTER_GMAIL_HISTORY_V1, ADAPTER_GRAPH_MESSAGES_DELTA_V1};

/// Evidence predicates an observation source can support after intersection with
/// the kernel capability matrix and the active grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Predicate {
    /// Discover new or changed items without a pre-existing objective.
    Discovery,
    /// Establish positive arrival of an in-scope inbound reply.
    PositiveReply,
    /// Establish strict absence of any qualifying reply over an approved interval.
    StrictNegativeAbsence,
}

impl Predicate {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "discovery" => Some(Self::Discovery),
            "positive_reply" => Some(Self::PositiveReply),
            "strict_negative_absence" => Some(Self::StrictNegativeAbsence),
            _ => None,
        }
    }
}

/// Kernel-supported predicates per native adapter kind.
/// Phase 1A: `gmail_history_v1` anchors `/profile` `historyId` prior to seeding
/// and replays complete monotonic history (`history_replay_complete`), so it is
/// certified for `StrictNegativeAbsence` when gap-free and unambiguous.
/// `graph_messages_delta_v1` remains eventual synchronization (`eventual_delta`)
/// and stays uncertified for strict negative absence.
fn kernel_supported_for_adapter(adapter_kind: &str) -> &'static [Predicate] {
    match adapter_kind {
        ADAPTER_GMAIL_HISTORY_V1 => &[Predicate::Discovery, Predicate::PositiveReply, Predicate::StrictNegativeAbsence],
        ADAPTER_GRAPH_MESSAGES_DELTA_V1 => &[Predicate::Discovery, Predicate::PositiveReply],
        #[cfg(test)]
        "synthetic_strict_v1" => &[Predicate::Discovery, Predicate::PositiveReply, Predicate::StrictNegativeAbsence],
        _ => &[Predicate::Discovery],
    }
}

/// Intersect descriptor-advertised predicates with kernel-supported semantics
/// and whether the person currently holds an active grant.
pub fn effective_predicates(adapter_kind: &str, advertised: &[String], has_active_grant: bool) -> Vec<Predicate> {
    if !has_active_grant {
        return Vec::new();
    }
    let allowed = kernel_supported_for_adapter(adapter_kind);
    let mut out = Vec::new();
    for raw in advertised {
        if let Some(p) = Predicate::parse(raw) {
            if allowed.contains(&p) && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Whether an [`ObservationPageV1`] can satisfy a strict negative absence check.
/// Always returns `false` when:
/// - the adapter is not certified for strict negative absence,
/// - the page is incomplete,
/// - any coverage gap is present (e.g. `history_lost`, `deletion_gap`, `provider_lag`, `foreign_link`, `import_ambiguity`),
/// - any item carries `ambiguous_import` or `unknown` timing precision,
/// - or `completeness_basis` is not a certified complete basis (rejects `"eventual_delta"`, `"discovery_only"`, `"incomplete"`).
pub fn page_satisfies_strict_absence(page: &ObservationPageV1) -> bool {
    if !kernel_supported_for_adapter(&page.adapter_kind).contains(&Predicate::StrictNegativeAbsence) {
        return false;
    }
    if !page.complete || !page.gaps.is_empty() {
        return false;
    }
    if matches!(page.completeness_basis.as_str(), "discovery_only" | "eventual_delta" | "incomplete" | "") {
        return false;
    }
    if page.adapter_kind == ADAPTER_GMAIL_HISTORY_V1 && page.completeness_basis != "history_replay_complete" {
        return false;
    }
    !page.changes.iter().any(|c| matches!(c.timing_precision.as_str(), "ambiguous_import" | "unknown"))
}
