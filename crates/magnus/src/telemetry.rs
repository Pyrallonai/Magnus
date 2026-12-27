//! Phase 0: End-to-End Autonomous Completion Rate (ECR) and objective telemetry.
//!
//! Pure read-only projection over [`State`] deriving per-objective intervention
//! counts, wall time, token/cache-hit ratios, spend, verified outputs, and
//! false-stop counts strictly from recorded events — zero extra LLM calls.

use crate::api::who;
use crate::api_error::ApiResult;
use crate::kernel::Kernel;
use crate::open_work::{Item as WorkItem, Status as WorkStatus};
use crate::staging::Resolution;
use crate::state::inbox::WAITS_OF_A_RUN;
use crate::state::{State, Status as RunStatus};
use axum::extract::State as AxumState;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

const PERCENT_SCALE: f64 = 100.0;
const ROUND2_FACTOR: f64 = 100.0;
const ROUND4_FACTOR: f64 = 10_000.0;
const MILLIS_PER_SECOND: f64 = 1000.0;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ObjectiveTelemetry {
    pub id: String,
    pub status: String,
    pub revision: u64,
    pub runs_count: usize,
    pub intervention_count: usize,
    pub wall_time_secs: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_ratio_pct: f64,
    pub spend_usd: f64,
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
    pub false_stop_count: usize,
    pub false_stop_rate_pct: f64,
    pub total_spend_usd: f64,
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

fn collect_lineage_runs(s: &State, item: &WorkItem, excluded_thread_runs: &mut BTreeSet<String>) -> BTreeSet<String> {
    let mut ids = collect_direct_runs(s, item);
    if let Some(thread_id) = item.thread.as_deref() {
        let mut added = Vec::new();
        for t in s.tasks.values() {
            if t.person == item.person
                && t.chat.as_ref().map(|c| c.thread.as_str()) == Some(thread_id)
                && s.runs.contains_key(&t.run_id)
                && !excluded_thread_runs.contains(&t.run_id)
                && ids.insert(t.run_id.clone())
            {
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

fn objective_metrics(s: &State, item: &WorkItem, now: DateTime<Utc>, excluded_thread_runs: &mut BTreeSet<String>) -> ObjectiveTelemetry {
    let run_ids = collect_lineage_runs(s, item, excluded_thread_runs);
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    let mut spend_usd = 0.0f64;
    let mut verified_outputs = BTreeSet::new();
    let mut earliest = item.at;
    let mut latest_end: Option<DateTime<Utc>> = None;
    let mut any_run_failed = false;
    let mut all_runs_ended = !run_ids.is_empty();

    for e in &item.evidence_refs {
        verified_outputs.insert(format!("ev:{e}"));
    }
    for b in &item.branches {
        for e in &b.evidence_refs {
            verified_outputs.insert(format!("ev:{e}"));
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
        for (out_id, _, _, _) in &run.outputs {
            verified_outputs.insert(format!("out:{out_id}"));
        }
        for intent in run.intents.values() {
            if intent.issuer == "model" && intent.result.as_ref().is_some_and(|r| !r.is_error && r.status == "done") {
                verified_outputs.insert(format!("intent:{}:{}", run.id, intent.call_id));
            }
        }
    }

    let mut intervention_count = 0usize;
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
            }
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
        }
    }
    if item.owner_control.as_deref() == Some("owner") {
        intervention_count += 1;
    }

    let end_at = match item.status {
        WorkStatus::Done | WorkStatus::HandedBack => latest_end.map_or(item.changed, |e| e.max(item.changed)),
        _ => now,
    };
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
        wall_time_secs,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        spend_usd: round4(spend_usd),
        verified_output_count,
        autonomous_complete,
        false_stop,
    }
}

/// Compute per-objective ECR and efficiency telemetry for one owner.
pub fn objectives_for_person(s: &State, person: &str, now: DateTime<Utc>) -> EcrSummary {
    let mut items: Vec<&WorkItem> = s.open_work.of(person).collect();
    items.sort_by_key(|i| (i.at, i.id.clone()));
    let mut excluded_thread_runs = BTreeSet::new();
    for item in &items {
        excluded_thread_runs.extend(collect_direct_runs(s, item));
    }
    let objectives: Vec<ObjectiveTelemetry> = items.into_iter().map(|i| objective_metrics(s, i, now, &mut excluded_thread_runs)).collect();

    let total_objectives = objectives.len();
    let completed_objectives = objectives.iter().filter(|o| o.status == "done").count();
    let autonomous_completed_objectives = objectives.iter().filter(|o| o.autonomous_complete).count();
    let total_interventions: usize = objectives.iter().map(|o| o.intervention_count).sum();
    let false_stop_count = objectives.iter().filter(|o| o.false_stop).count();
    let total_spend_usd = round4(objectives.iter().map(|o| o.spend_usd).sum());
    let input_tokens: u64 = objectives.iter().map(|o| o.input_tokens).sum();
    let output_tokens: u64 = objectives.iter().map(|o| o.output_tokens).sum();
    let cache_read_tokens: u64 = objectives.iter().map(|o| o.cache_read_tokens).sum();
    let cache_write_tokens: u64 = objectives.iter().map(|o| o.cache_write_tokens).sum();
    let verified_outcomes = objectives.iter().filter(|o| o.status == "done" && o.verified_output_count > 0).count();

    let ecr_pct = if total_objectives > 0 { round2(PERCENT_SCALE * (autonomous_completed_objectives as f64) / (total_objectives as f64)) } else { 0.0 };
    let false_stop_rate_pct = if total_objectives > 0 { round2(PERCENT_SCALE * (false_stop_count as f64) / (total_objectives as f64)) } else { 0.0 };
    let avg_interventions_per_completed = (completed_objectives > 0).then(|| round2((total_interventions as f64) / (completed_objectives as f64)));
    let cost_per_verified_outcome_usd = (verified_outcomes > 0).then(|| round4(total_spend_usd / (verified_outcomes as f64)));

    EcrSummary {
        total_objectives,
        completed_objectives,
        autonomous_completed_objectives,
        ecr_pct,
        total_interventions,
        avg_interventions_per_completed,
        false_stop_count,
        false_stop_rate_pct,
        total_spend_usd,
        cost_per_verified_outcome_usd,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        objectives,
    }
}

/// Aggregate cache-hit and objective ECR signals for `[start, end)` (used by `admin_app/roi.rs`).
pub fn aggregate_for_window(s: &State, start: DateTime<Utc>, end: DateTime<Utc>, now: DateTime<Utc>) -> WindowTelemetry {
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
    let mut items: Vec<&WorkItem> = s.open_work.all().filter(|item| item.at >= start && item.at < end).collect();
    items.sort_by_key(|i| (i.at, i.id.clone()));
    let mut excluded_thread_runs = BTreeSet::new();
    for item in &items {
        excluded_thread_runs.extend(collect_direct_runs(s, item));
    }
    for item in items {
        objectives_total += 1;
        let m = objective_metrics(s, item, now, &mut excluded_thread_runs);
        if m.status == "done" {
            objectives_completed += 1;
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

    WindowTelemetry {
        cache_read_tokens,
        cache_write_tokens,
        cache_hit_ratio_pct: cache_hit_ratio_pct(input_tokens, cache_read_tokens),
        objectives_total,
        objectives_completed,
        objectives_autonomous_completed,
        ecr_pct,
        false_stop_rate_pct,
    }
}

async fn objectives_route(AxumState(k): AxumState<Arc<Kernel>>, headers: HeaderMap) -> ApiResult {
    let p = who(&k, &headers).await?;
    let summary = k.read(|s| objectives_for_person(s, &p.id, Utc::now()));
    Ok(Json(summary).into_response())
}
