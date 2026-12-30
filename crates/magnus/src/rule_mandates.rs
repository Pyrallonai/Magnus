//! Phase 2A & 2C: Blast-radius authority tiers, cumulative financial mandate
//! spend ledger, and streak-accurate trust promotion suggestions.
//!
//! Enforces:
//! - Tier 1 (`tier = Some(1)`): reversible/read/sandbox actions only; never covers
//!   `Risk::Irreversible` or `Risk::Financial`.
//! - Tier 2 (`tier = Some(2)`): bounded external / financial mandates with explicit
//!   destinations (or `*:reversible`) and cumulative `max_financial_usd` ledger cap.
//! - Tier 3 (`tier = Some(3)`): high-impact / irreversible actions that ALWAYS
//!   require explicit owner approval (`Effect::Allow` rejected at creation and
//!   refused at runtime).
//! - Cumulative financial spend ledger per rule across committed intents,
//!   unresolved attempts, and pending grace-window reservations.
//! - Consecutive approval streaks for `/v1/rules/suggestions` that reset to zero
//!   on any rejection, dismissal, or human edit.

use crate::rules::{normalized, Compiled, Effect, Rule, MAX_GRACE_WINDOW_SECS, MAX_RULE_FINANCIAL_USD, REVERSIBLE_TOOLS_WILDCARD};
use crate::staging::Resolution;
use crate::state::State;
use crate::tools::Risk;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Minimum consecutive unedited approvals before suggesting a standing allow rule for irreversible actions.
const TRUST_GRADUATION_MIN_APPROVALS: usize = 3;
/// Minimum consecutive unedited approvals before suggesting a standing allow rule for reversible writes.
const TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS: usize = 2;

/// Extract a positive USD amount from an action's input if unambiguously in USD.
pub(crate) fn extract_financial_usd(input: &Value) -> Option<f64> {
    let cur = input.get("currency").and_then(Value::as_str).map(|s| s.trim().to_ascii_uppercase());
    if cur.as_deref().is_some_and(|c| c != "USD") {
        return None;
    }
    let raw = if let Some(v) = input.get("amount_usd").and_then(Value::as_f64) {
        Some(v)
    } else if cur.as_deref() == Some("USD") || cur.is_none() {
        input.get("amount").and_then(Value::as_f64).or_else(|| input.get("amount_cents").and_then(Value::as_f64).map(|c| c / 100.0))
    } else {
        None
    }?;
    (raw.is_finite() && raw > 0.0).then_some(raw)
}

/// Validate and attach blast-radius mandate parameters (`grace_window_secs`,
/// `tier`, `max_financial_usd`, `expires_at`) onto a compiled rule.
pub(crate) fn apply_mandate_fields(
    compiled: &mut Compiled,
    effect: Effect,
    grace_window_secs: Option<u64>,
    tier: Option<u8>,
    max_financial_usd: Option<f64>,
    expires_at: Option<DateTime<Utc>>,
) -> Result<(), String> {
    if let Some(t) = tier {
        if !(1..=3).contains(&t) {
            return Err("tier must be 1, 2, or 3".into());
        }
        if t == 3 && effect == Effect::Allow {
            return Err("Tier-3 high-impact actions always require explicit owner approval and cannot use effect 'allow'".into());
        }
        if t == 2 && effect == Effect::Allow && compiled.destinations.is_empty() && compiled.tool != REVERSIBLE_TOOLS_WILDCARD {
            return Err("Tier-2 standing mandates must bind explicit destinations or *:reversible".into());
        }
        compiled.tier = Some(t);
    }
    if let Some(secs) = grace_window_secs {
        if secs > MAX_GRACE_WINDOW_SECS {
            return Err(format!("grace_window_secs must be at most {MAX_GRACE_WINDOW_SECS}"));
        }
        if effect == Effect::Allow && secs > 0 {
            compiled.grace_window_secs = Some(secs);
        }
    }
    if let Some(cap) = max_financial_usd {
        if !cap.is_finite() || cap <= 0.0 || cap > MAX_RULE_FINANCIAL_USD {
            return Err(format!("max_financial_usd must be between 0 and {MAX_RULE_FINANCIAL_USD}"));
        }
        if effect == Effect::Allow {
            compiled.max_financial_usd = Some(cap);
        }
    }
    compiled.expires_at = expires_at;
    Ok(())
}

/// Enforce `Compiled.tier` against an action's runtime [`Risk`] class.
pub(crate) fn tier_permits_auto_allow(c: &Compiled, risk: Risk) -> bool {
    match c.tier {
        Some(3) => false,
        Some(1) => matches!(risk, Risk::Read | Risk::Sandbox | Risk::ReversibleWrite),
        Some(2) | None => true,
        Some(_) => false,
    }
}

/// Cumulative USD already spent or reserved under standing rule `rule.id`.
/// Sums:
/// 1. Every recorded `Ev::Rule(Change::Used { id, run, call_id })` whose linked
///    intent or staged send succeeded or has `"unknown"` reconciliation state.
/// 2. Every currently active (unconsumed, uncancelled) grace-window reservation
///    referencing `mandate_rule_id == Some(rule.id)`.
pub(crate) fn rule_financial_spent_usd(s: &State, rule: &Rule) -> f64 {
    let mut total = 0.0f64;
    let mut counted_staged = BTreeSet::new();

    for (run_id, call_id) in &rule.uses {
        if let Some(st) = s.staged.get(call_id) {
            counted_staged.insert(st.id.clone());
            if matches!(st.resolution, Some(Resolution::Sent)) {
                if let Some(amt) = extract_financial_usd(&st.input) {
                    total += amt;
                }
            }
            continue;
        }
        if let Some(run) = s.runs.get(run_id) {
            if let Some(intent) = run.intents.values().find(|i| i.call_id == *call_id) {
                let failed_cleanly = intent.result.as_ref().is_some_and(|r| r.is_error && r.status != "unknown");
                if !failed_cleanly {
                    if let Some(amt) = extract_financial_usd(&intent.input) {
                        total += amt;
                    }
                }
            }
        }
    }

    for st in s.staged.all() {
        if counted_staged.contains(&st.id) || st.resolution.is_some() {
            continue;
        }
        let active_for_rule = st.reservation.as_ref().is_some_and(|resv| !resv.cancelled && resv.mandate_rule_id.as_deref() == Some(rule.id.as_str()));
        if active_for_rule {
            if let Some(amt) = extract_financial_usd(&st.input) {
                total += amt;
            }
        }
    }

    total
}

#[derive(Clone, Debug)]
struct DecisionSample {
    at_nanos: i64,
    ord: usize,
    connector: String,
    tool: String,
    reversible: bool,
    destination: String,
    clean_approve: bool,
}

/// Compute graduation suggestions for `person_id` from consecutive unedited
/// approvals across both Inbox approval cards and staged drafts.
/// Any rejection, dismissal, discard, or human edit resets the streak for that
/// target (and its shared domain pattern) to zero.
pub(crate) fn suggestions_for(s: &State, person_id: &str) -> Vec<Value> {
    let existing: Vec<Rule> = s.rules.of(person_id).into_iter().filter(|r| r.live() && r.effect() == Effect::Allow).collect();
    let is_covered = |connector: &str, tool: &str, reversible: bool, dest: &str| {
        existing.iter().any(|r| {
            r.compiled.as_ref().is_some_and(|c| {
                c.connector == connector
                    && (c.tool == tool || (reversible && c.tool == REVERSIBLE_TOOLS_WILDCARD))
                    && (c.destinations.iter().any(|d| d == dest) || crate::rule_patterns::compiled_destinations_match(&c.destinations, c.effect, dest))
            })
        })
    };

    let mut samples: Vec<DecisionSample> = Vec::new();
    let mut covered_approvals: BTreeSet<(Option<String>, String, String)> = BTreeSet::new();
    let mut ord = 0usize;

    // 1. Resolved Inbox approval cards (captures approvals, rejections, dismissals, and edits).
    for item in s.inbox.items().values() {
        if item.person != person_id || item.kind != "approval" {
            continue;
        }
        let Some((ref decision, _, _, ref by)) = item.resolution else {
            continue;
        };
        if !by.starts_with("person:") && decision != "reject" && decision != "dismiss" {
            continue;
        }
        let risk = item.details["risk"].as_str().unwrap_or_default();
        if matches!(risk, "financial" | "payment") {
            continue;
        }
        let reversible = risk == "reversible_write";
        let tool = item.details["tool"].as_str().unwrap_or_default();
        let Some((connector, _)) = tool.split_once("__") else {
            continue;
        };
        let input_hash = item.details["input_hash"].as_str().unwrap_or_default().to_string();
        covered_approvals.insert((item.task.clone(), tool.to_string(), input_hash));
        let edited = !item.details["edited_input"].is_null() || decision == "edit";
        let clean_approve = decision == "approve" && !edited;
        let resolved_ts = s.inbox.items_resolved_at().get(&item.id).copied().unwrap_or(item.created_at).timestamp_nanos_opt().unwrap_or(0);
        let dests: Vec<String> =
            item.details["destinations"].as_array().map(|arr| arr.iter().filter_map(|v| v.as_str().map(normalized)).filter(|d| !d.is_empty()).collect()).unwrap_or_default();
        for d in dests {
            ord += 1;
            samples.push(DecisionSample { at_nanos: resolved_ts, ord, connector: connector.to_string(), tool: tool.to_string(), reversible, destination: d, clean_approve });
        }
    }

    // 2. Standalone `Ev::Approval` entries whose Inbox `Item` was not present.
    for (idx, ap) in s.inbox.approvals().iter().enumerate() {
        let key = (Some(ap.task.clone()), ap.tool.clone(), ap.input_hash.clone().unwrap_or_default());
        if ap.person != person_id || covered_approvals.contains(&key) {
            continue;
        }
        if !ap.by.starts_with("person:") && ap.by != person_id {
            continue;
        }
        if matches!(ap.risk.as_deref(), Some("financial" | "payment")) {
            continue;
        }
        let reversible = ap.risk.as_deref() == Some("reversible_write");
        let Some((connector, _)) = ap.tool.split_once("__") else {
            continue;
        };
        for d in ap.destinations.as_deref().unwrap_or(&[]) {
            let norm = normalized(d);
            if norm.is_empty() {
                continue;
            }
            ord += 1;
            samples.push(DecisionSample { at_nanos: idx as i64, ord, connector: connector.to_string(), tool: ap.tool.clone(), reversible, destination: norm, clean_approve: true });
        }
    }

    // 3. Staged item resolutions by the person (`Sent` increments; `Edited`/`Discarded` resets).
    for st in s.staged.all() {
        if st.person != person_id {
            continue;
        }
        let Some(outcome) = st.resolution else {
            continue;
        };
        let Some(by) = s.staged.resolved_by(&st.id) else {
            continue;
        };
        if !by.starts_with("person:") {
            continue;
        }
        let clean_approve = match outcome {
            Resolution::Sent => true,
            Resolution::Edited | Resolution::Discarded => false,
            Resolution::SentExternally | Resolution::DeletedExternally | Resolution::Replied => continue,
        };
        let connector = if !st.app.is_empty() { st.app.as_str() } else { st.tool.split_once("__").map_or("", |(c, _)| c) };
        if connector.is_empty() {
            continue;
        }
        let ts = st.created_at.timestamp_nanos_opt().unwrap_or(0);
        for prov in &st.provenance {
            let norm = normalized(&prov.destination);
            if norm.is_empty() {
                continue;
            }
            ord += 1;
            samples.push(DecisionSample { at_nanos: ts, ord, connector: connector.to_string(), tool: st.tool.clone(), reversible: false, destination: norm, clean_approve });
        }
    }

    samples.sort_by_key(|x| (x.at_nanos, x.ord));

    type SuggestionKey = (String, String, String);
    type PatternStats = (usize, bool, BTreeSet<String>);
    let mut counts: BTreeMap<SuggestionKey, (usize, bool)> = BTreeMap::new();
    let mut pattern_counts: BTreeMap<SuggestionKey, PatternStats> = BTreeMap::new();

    for sample in samples {
        let exact_key = (sample.connector.clone(), sample.tool.clone(), sample.destination.clone());
        if sample.clean_approve {
            if !is_covered(&sample.connector, &sample.tool, sample.reversible, &sample.destination) {
                let entry = counts.entry(exact_key).or_insert((0, true));
                entry.0 += 1;
                entry.1 = entry.1 && sample.reversible;
            }
        } else {
            counts.remove(&exact_key);
        }

        if let Some(pat) = crate::rule_patterns::shared_narrow_pattern(std::slice::from_ref(&sample.destination)) {
            let pat_str = pat.canonical();
            let pat_key = (sample.connector.clone(), sample.tool.clone(), pat_str.clone());
            if sample.clean_approve {
                if !is_covered(&sample.connector, &sample.tool, sample.reversible, &pat_str) {
                    let pe = pattern_counts.entry(pat_key).or_insert_with(|| (0, true, BTreeSet::new()));
                    pe.0 += 1;
                    pe.1 = pe.1 && sample.reversible;
                    pe.2.insert(sample.destination);
                }
            } else {
                pattern_counts.remove(&pat_key);
            }
        }
    }

    let mut out: Vec<(SuggestionKey, usize)> = counts
        .into_iter()
        .filter_map(|(k, (n, rev))| {
            let min = if rev { TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS } else { TRUST_GRADUATION_MIN_APPROVALS };
            (n >= min).then_some((k, n))
        })
        .collect();
    for (k, (n, rev, distinct)) in pattern_counts {
        let min = if rev { TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS } else { TRUST_GRADUATION_MIN_APPROVALS };
        if distinct.len() >= 2 && n >= min {
            out.push((k, n));
        }
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    out.into_iter()
        .take(8)
        .map(|((connector, tool, destination), count)| {
            let words = format!("Allow {tool} to {destination} (approved {count} consecutive times)");
            json!({
                "connector": connector,
                "tool": tool,
                "destination": destination,
                "count": count,
                "suggested_grace_window_secs": crate::staging::DEFAULT_SUGGESTED_GRACE_SECS,
                "words": words,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::compile;

    #[test]
    fn tier_3_rejects_allow_and_tier_1_blocks_irreversible_or_financial() {
        let mut c = compile("alice", "stripe", "stripe__refund", &["bob@acme.example".into()], false, Effect::Allow).unwrap();
        assert!(apply_mandate_fields(&mut c, Effect::Allow, Some(300), Some(3), Some(50.0), None).is_err(), "Tier 3 must reject Effect::Allow");
        apply_mandate_fields(&mut c, Effect::Allow, Some(300), Some(2), Some(50.0), None).unwrap();
        assert!(tier_permits_auto_allow(&c, Risk::Financial));

        let mut t1 = compile("alice", "linear", "*:reversible", &[], false, Effect::Allow).unwrap();
        apply_mandate_fields(&mut t1, Effect::Allow, None, Some(1), None, None).unwrap();
        assert!(tier_permits_auto_allow(&t1, Risk::ReversibleWrite));
        assert!(!tier_permits_auto_allow(&t1, Risk::Irreversible));
        assert!(!tier_permits_auto_allow(&t1, Risk::Financial));
    }
}
