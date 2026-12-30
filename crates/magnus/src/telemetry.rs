//! Phase 0: End-to-End Autonomous Completion Rate (ECR) and objective telemetry.
//!
//! Pure read-only projection over [`State`] deriving per-objective intervention
//! counts, human intervention minutes, wall time, token/cache-hit ratios, spend,
//! reasoning-tier breakdown, verified outputs, and false-stop counts strictly
//! from recorded events — zero extra LLM calls.

use crate::api::who;
use crate::api_error::ApiResult;
use crate::kernel::Kernel;
use crate::open_work::{BranchStatus, Item as WorkItem, Status as WorkStatus};
use crate::staging::Resolution;
use crate::state::inbox::WAITS_OF_A_RUN;
use crate::state::{State, Status as RunStatus};
use crate::tools::Risk;
use axum::extract::State as AxumState;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const PERCENT_SCALE: f64 = 100.0;
const ROUND2_FACTOR: f64 = 100.0;
const ROUND4_FACTOR: f64 = 10_000.0;
const MILLIS_PER_SECOND: f64 = 1000.0;
const SECONDS_PER_MINUTE: f64 = 60.0;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ObjectiveTelemetry {
    pub id: String,
    pub status: String,
    pub revision: u64,
    pub runs_count: usize,
    pub intervention_count: usize,
    pub intervention_minutes: f64,
    pub wall_time_secs: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_ratio_pct: f64,
    pub spend_usd: f64,
    pub by_reasoning_tier: BTreeMap<String, f64>,
    pub verified_output_count: usize,
    pub autonomous_complete: bool,
    pub false_stop: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EcrSummary {
    pub total_objectives: usize,
    pub completed_objectives: usize,
    pub autonomous_completed_objectives: usize,
    pub ecr_pct: f64,
    pub total_interventions: usize,
    pub avg_interventions_per_completed: Option<f64>,
    pub total_intervention_minutes: f64,
    pub avg_intervention_minutes_per_completed: Option<f64>,
    pub false_stop_count: usize,
    pub false_stop_rate_pct: f64,
    pub total_spend_usd: f64,
    pub by_reasoning_tier: BTreeMap<String, f64>,
    pub cost_per_verified_outcome_usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_ratio_pct: f64,
    pub objectives: Vec<ObjectiveTelemetry>,
}

/// Privacy-preserving aggregate window summary folded into `GET /v1/admin/roi`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowTelemetry {
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_ratio_pct: f64,
    pub objectives_total: usize,
    pub objectives_completed: usize,
    pub objectives_autonomous_completed: usize,
    pub ecr_pct: f64,
    pub false_stop_rate_pct: f64,
    pub avg_intervention_minutes_per_completed: Option<f64>,
}

pub fn router() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/telemetry/objectives", get(objectives_route))
}

fn round2(v: f64) -> f64 {
    (v * ROUND2_FACTOR).round() / ROUND2_FACTOR
}

fn round4(v: f64) -> f64 {
    (v * ROUND4_FACTOR).round() / ROUND4_FACTOR
}

pub fn cache_hit_ratio_pct(input_tokens: u64, cache_read_tokens: u64) -> f64 {
    let denom = input_tokens.saturating_add(cache_read_tokens);
    if denom == 0 {
        0.0
    } else {
        round2(PERCENT_SCALE * (cache_read_tokens as f64) / (denom as f64))
    }
}

fn collect_direct_runs(s: &State, item: &WorkItem) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    if !item.run.is_empty() && s.runs.contains_key(&item.run) {
        ids.insert(item.run.clone());
    }
    for r in &item.woken_runs {
        if s.runs.contains_key(r) {
            ids.insert(r.clone());
        }
    }
    for b in &item.branches {
        if let Some(br) = b.run_id.as_deref() {
            if s.runs.contains_key(br) {
                ids.insert(br.to_string());
            }
        }
        if let Some(bt) = b.task_id.as_deref() {
            for r in s.runs.values() {
                if r.person == item.person && r.task == bt {
                    ids.insert(r.id.clone());
                }
            }
        }
    }
    if let Some(task_id) = item.task.as_deref() {
        for r in s.runs.values() {
            if r.person == item.person && r.task == task_id {
                ids.insert(r.id.clone());
            }
        }
    }
    expand_sub_agent_descendants(s, &mut ids);
    ids
}

fn expand_sub_agent_descendants(s: &State, ids: &mut BTreeSet<String>) {
    let mut frontier: Vec<String> = ids.iter().cloned().collect();
    while let Some(parent) = frontier.pop() {
        for (_, child) in s.sub_agents.below(&parent) {
            if s.runs.contains_key(&child.child) && ids.insert(child.child.clone()) {
                frontier.push(child.child);
            }
        }
    }
}

/// Attribute runs to an objective strictly from direct/woken/branch/sub-agent
/// lineage plus same-thread non-background runs occurring within the objective's
/// active `[item.at, closed_at]` window (preventing unrelated past/future chat
/// turns in the same thread from inflating objective telemetry).
fn collect_lineage_runs(s: &State, item: &WorkItem, excluded_thread_runs: &mut BTreeSet<String>) -> BTreeSet<String> {
    let mut ids = collect_direct_runs(s, item);
    if let Some(thread_id) = item.thread.as_deref() {
        let closed_at = (!item.status.open()).then_some(item.changed);
        let mut added = Vec::new();
        for t in s.tasks.values() {
            if t.person != item.person || t.background() || t.chat.as_ref().map(|c| c.thread.as_str()) != Some(thread_id) {
                continue;
            }
            if t.created_at < item.at || closed_at.is_some_and(|end| t.created_at > end) {
                continue;
            }
            if s.runs.contains_key(&t.run_id) && !excluded_thread_runs.contains(&t.run_id) && ids.insert(t.run_id.clone()) {
                added.push(t.run_id.clone());
            }
        }
        for r in added {
            excluded_thread_runs.insert(r);
        }
        expand_sub_agent_descendants(s, &mut ids);
    }
    ids
}

fn tool_changes_state_from_state(s: &State, tool: &str) -> bool {
    if let Some(b) = crate::tools::builtin(tool) {
        return b.risk.changes_state();
    }
    if let Some((app, remote)) = tool.split_once("__") {
        if let Some(conn) = s.apps.connectors().get(app) {
            if let Some(r_str) = conn.tools.get(remote).map(|v| v.risk.as_str()) {
                if let Some(risk) = Risk::parse(r_str) {
                    return risk.changes_state();
                }
            }
        }
        let r = remote.to_ascii_lowercase();
        let read_like = r.starts_with("list") || r.starts_with("get") || r.starts_with("read") || r.starts_with("search") || r.starts_with("find") || r.starts_with("fetch");
        return !read_like;
    }
    false
}

fn evidence_ref_is_verified(s: &State, person: &str, ev_ref: &str) -> bool {
    if let Some(art) = s.artifact(person, ev_ref) {
        return art.verification.as_ref().is_none_or(|v| v.ok);
    }
    !ev_ref.trim().is_empty()
}

fn objective_metrics(s: &State, item: &WorkItem, now: DateTime<Utc>, excluded_thread_runs: &mut BTreeSet<String>, is_state_change: &dyn Fn(&str) -> bool) -> ObjectiveTelemetry {
    let run_ids = collect_lineage_runs(s, item, excluded_thread_runs);
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    let mut spend_usd = 0.0f64;
    let mut by_reasoning_tier: BTreeMap<String, f64> = BTreeMap::new();
    let mut verified_outputs = BTreeSet::new();
    let mut earliest = item.at;
    let mut latest_end: Option<DateTime<Utc>> = None;
    let mut any_run_failed = false;
    let mut all_runs_ended = !run_ids.is_empty();

    for e in &item.evidence_refs {
        if evidence_ref_is_verified(s, &item.person, e) {
            verified_outputs.insert(format!("ev:{e}"));
        }
    }
    for b in &item.branches {
        if b.status == BranchStatus::Completed {
            for e in &b.evidence_refs {
                if evidence_ref_is_verified(s, &item.person, e) {
                    verified_outputs.insert(format!("ev:{e}"));
                }
            }
        }
    }

    for run_id in &run_ids {
        let Some(run) = s.runs.get(run_id) else {
            continue;
        };
        if run.created_at < earliest {
            earliest = run.created_at;
        }
        if let Some(ended) = run.ended_at {
            latest_end = Some(latest_end.map_or(ended, |prev| prev.max(ended)));
        } else {
            all_runs_ended = false;
        }
        if run.status == RunStatus::Failed {
            any_run_failed = true;
        }
        input_tokens = input_tokens.saturating_add(run.tokens.input);
        output_tokens = output_tokens.saturating_add(run.tokens.output);
        cache_read_tokens = cache_read_tokens.saturating_add(run.tokens.cache_read);
        cache_write_tokens = cache_write_tokens.saturating_add(run.tokens.cache_write);
        spend_usd += run.usd;
        if run.usd > 0.0 {
            let tier = run.reasoning().unwrap_or("default");
            *by_reasoning_tier.entry(tier.to_string()).or_default() += run.usd;
        }
        for (out_id, _, _, _) in &run.outputs {
            if evidence_ref_is_verified(s, &item.person, out_id) {
                verified_outputs.insert(format!("out:{out_id}"));
            }
        }
        for (ver_key, (passed, _, _)) in &run.verified {
            if *passed {
                verified_outputs.insert(format!("readback:{}:{ver_key}", run.id));
            }
        }
        for intent in run.intents.values() {
            if intent.issuer == "model" && is_state_change(&intent.tool) && intent.result.as_ref().is_some_and(|r| !r.is_error && r.status == "done") {
                verified_outputs.insert(format!("effect:{}:{}", run.id, intent.call_id));
            }
        }
    }
    for v in by_reasoning_tier.values_mut() {
        *v = round4(*v);
    }

    let end_at = match item.status {
        WorkStatus::Done | WorkStatus::HandedBack => latest_end.map_or(item.changed, |e| e.max(item.changed)),
        _ => now,
    };

    let mut intervention_count = 0usize;
    let mut intervention_millis = 0i64;
    for inbox_item in s.inbox.items().values() {
        if inbox_item.person != item.person {
            continue;
        }
        let matches_run = inbox_item.run.as_deref().is_some_and(|r| run_ids.contains(r));
        let matches_task = inbox_item.task.as_deref().is_some_and(|t| item.task.as_deref() == Some(t));
        if !matches_run && !matches_task {
            continue;
        }
        if WAITS_OF_A_RUN.contains(&inbox_item.kind.as_str()) || inbox_item.kind == "peer_ask" {
            let superseded = inbox_item.resolution.as_ref().is_some_and(|r| r.0 == "superseded");
            if !superseded {
                intervention_count += 1;
                let resolved_at = s.inbox.items_resolved_at().get(&inbox_item.id).copied().unwrap_or(end_at);
                intervention_millis += resolved_at.signed_duration_since(inbox_item.created_at).num_milliseconds().max(0);
            }
        }
    }
    for (_, takeover_runs, started_at, ended_at) in s.computers.takeover_windows() {
        if takeover_runs.iter().any(|r| run_ids.contains(r)) {
            let close_at = ended_at.unwrap_or(end_at);
            intervention_millis += close_at.signed_duration_since(*started_at).num_milliseconds().max(0);
        }
    }
    for staged in s.staged.all() {
        if staged.person != item.person {
            continue;
        }
        let matches = run_ids.contains(&staged.run) || item.task.as_deref() == Some(staged.task.as_str());
        if !matches {
            continue;
        }
        // Unattended grace-window auto-sends resolved by `kernel:grace` require
        // zero human intervention; explicit Cancel/Edit/SendNow by `person:*` still counts.
        if s.staged.resolved_by(&staged.id) == Some("kernel:grace") {
            continue;
        }
        if matches!(staged.resolution, Some(Resolution::Sent | Resolution::Edited | Resolution::Discarded)) {
            intervention_count += 1;
            let resolved_at = s.staged.resolved_at(&staged.id).unwrap_or(end_at);
            intervention_millis += resolved_at.signed_duration_since(staged.created_at).num_milliseconds().max(0);
        }
    }
    if item.owner_control.as_deref() == Some("owner") {
        intervention_count += 1;
    }

    let intervention_minutes = round2((intervention_millis as f64) / (MILLIS_PER_SECOND * SECONDS_PER_MINUTE));
    let wall_time_secs = round2((end_at.signed_duration_since(earliest).num_milliseconds().max(0) as f64) / MILLIS_PER_SECOND);
    let verified_output_count = verified_outputs.len();
    let autonomous_complete = item.status == WorkStatus::Done && intervention_count == 0 && verified_output_count > 0;
    // A false stop is an item that failed or stayed Active after every linked
    // run ended without an explicit blocker, registered wait, or owner pause.
    let stalled_without_reason = item.status == WorkStatus::Active && !item.paused && item.blocker.is_none() && item.active_waits == 0 && all_runs_ended;
    let false_stop = item.status.open() && (stalled_without_reason || (any_run_failed && item.blocker.is_none() && item.active_waits == 0));

    ObjectiveTelemetry {
        id: item.id.clone(),
        status: crate::open_work::status_str(item.status).to_string(),
        revision: item.revision,
        runs_count: run_ids.len(),
        intervention_count,
        intervention_minutes,
        wall_time_secs,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        spend_usd: round4(spend_usd),
        by_reasoning_tier,
        verified_output_count,
        autonomous_complete,
        false_stop,
    }
}

pub fn objectives_for_person_with(s: &State, person: &str, now: DateTime<Utc>, is_state_change: &dyn Fn(&str) -> bool) -> EcrSummary {
    let mut items: Vec<&WorkItem> = s.open_work.of(person).collect();
    items.sort_by_key(|i| (i.at, i.id.clone()));
    let mut excluded_thread_runs = BTreeSet::new();
    for item in &items {
        excluded_thread_runs.extend(collect_direct_runs(s, item));
    }
    let objectives: Vec<ObjectiveTelemetry> = items.into_iter().map(|i| objective_metrics(s, i, now, &mut excluded_thread_runs, is_state_change)).collect();

    let total_objectives = objectives.len();
    let completed_objectives = objectives.iter().filter(|o| o.status == "done").count();
    let autonomous_completed_objectives = objectives.iter().filter(|o| o.autonomous_complete).count();
    let total_interventions: usize = objectives.iter().map(|o| o.intervention_count).sum();
    let total_intervention_minutes = round2(objectives.iter().map(|o| o.intervention_minutes).sum());
    let false_stop_count = objectives.iter().filter(|o| o.false_stop).count();
    let total_spend_usd = round4(objectives.iter().map(|o| o.spend_usd).sum());
    let mut by_reasoning_tier: BTreeMap<String, f64> = BTreeMap::new();
    for o in &objectives {
        for (tier, usd) in &o.by_reasoning_tier {
            *by_reasoning_tier.entry(tier.clone()).or_default() += *usd;
        }
    }
    for v in by_reasoning_tier.values_mut() {
        *v = round4(*v);
    }
    let input_tokens: u64 = objectives.iter().map(|o| o.input_tokens).sum();
    let output_tokens: u64 = objectives.iter().map(|o| o.output_tokens).sum();
    let cache_read_tokens: u64 = objectives.iter().map(|o| o.cache_read_tokens).sum();
    let cache_write_tokens: u64 = objectives.iter().map(|o| o.cache_write_tokens).sum();
    let verified_outcomes = objectives.iter().filter(|o| o.status == "done" && o.verified_output_count > 0).count();

    let ecr_pct = if total_objectives > 0 { round2(PERCENT_SCALE * (autonomous_completed_objectives as f64) / (total_objectives as f64)) } else { 0.0 };
    let false_stop_rate_pct = if total_objectives > 0 { round2(PERCENT_SCALE * (false_stop_count as f64) / (total_objectives as f64)) } else { 0.0 };
    let avg_interventions_per_completed = (completed_objectives > 0).then(|| round2((total_interventions as f64) / (completed_objectives as f64)));
    let avg_intervention_minutes_per_completed =
        (completed_objectives > 0).then(|| round2(objectives.iter().filter(|o| o.status == "done").map(|o| o.intervention_minutes).sum::<f64>() / (completed_objectives as f64)));
    let cost_per_verified_outcome_usd = (verified_outcomes > 0).then(|| round4(total_spend_usd / (verified_outcomes as f64)));

    EcrSummary {
        total_objectives,
        completed_objectives,
        autonomous_completed_objectives,
        ecr_pct,
        total_interventions,
        avg_interventions_per_completed,
        total_intervention_minutes,
        avg_intervention_minutes_per_completed,
        false_stop_count,
        false_stop_rate_pct,
        total_spend_usd,
        by_reasoning_tier,
        cost_per_verified_outcome_usd,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        objectives,
    }
}

/// Compute per-objective ECR and efficiency telemetry for one owner.
pub fn objectives_for_person(s: &State, person: &str, now: DateTime<Utc>) -> EcrSummary {
    objectives_for_person_with(s, person, now, &|tool| tool_changes_state_from_state(s, tool))
}

/// Aggregate cache-hit and objective ECR signals for `[start, end)` (used by `admin_app/roi.rs`).
pub fn aggregate_for_window(s: &State, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>) -> WindowTelemetry {
    aggregate_for_window_with(s, start, end, now, &|tool| tool_changes_state_from_state(s, tool))
}

pub fn aggregate_for_window_with(s: &State, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>, is_state_change: &dyn Fn(&str) -> bool) -> WindowTelemetry {
    let mut input_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    for r in s.runs.values() {
        if r.created_at >= start && r.created_at < end {
            input_tokens = input_tokens.saturating_add(r.tokens.input);
            cache_read_tokens = cache_read_tokens.saturating_add(r.tokens.cache_read);
            cache_write_tokens = cache_write_tokens.saturating_add(r.tokens.cache_write);
        }
    }

    let mut objectives_total = 0usize;
    let mut objectives_completed = 0usize;
    let mut objectives_autonomous_completed = 0usize;
    let mut false_stops = 0usize;
    let mut completed_intervention_mins = 0.0f64;
    let mut items: Vec<&WorkItem> = s.open_work.all().filter(|item| item.at >= start && item.at < end).collect();
    items.sort_by_key(|i| (i.at, i.id.clone()));
    let mut excluded_thread_runs = BTreeSet::new();
    for item in &items {
        excluded_thread_runs.extend(collect_direct_runs(s, item));
    }
    for item in items {
        objectives_total += 1;
        let m = objective_metrics(s, item, now, &mut excluded_thread_runs, is_state_change);
        if m.status == "done" {
            objectives_completed += 1;
            completed_intervention_mins += m.intervention_minutes;
        }
        if m.autonomous_complete {
            objectives_autonomous_completed += 1;
        }
        if m.false_stop {
            false_stops += 1;
        }
    }

    let ecr_pct = if objectives_total > 0 { round2(PERCENT_SCALE * (objectives_autonomous_completed as f64) / (objectives_total as f64)) } else { 0.0 };
    let false_stop_rate_pct = if objectives_total > 0 { round2(PERCENT_SCALE * (false_stops as f64) / (objectives_total as f64)) } else { 0.0 };
    let avg_intervention_minutes_per_completed = (objectives_completed > 0).then(|| round2(completed_intervention_mins / (objectives_completed as f64)));

    WindowTelemetry {
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        objectives_total,
        objectives_completed,
        objectives_autonomous_completed,
        ecr_pct,
        false_stop_rate_pct,
        avg_intervention_minutes_per_completed,
    }
}

async fn objectives_route(AxumState(k): AxumState<Arc<Kernel>>, headers: HeaderMap) -> ApiResult {
    let p = who(&k, &headers).await?;
    let is_state_change = |tool: &str| crate::boundary::facts(&k, tool).is_some_and(|f| f.risk.changes_state());
    let summary = k.read(|s| objectives_for_person_with(s, &p.id, Utc::now(), &is_state_change));
    Ok(Json(summary).into_response())
}
