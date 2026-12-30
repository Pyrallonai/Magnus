//! Privacy-preserving Business ROI & Autonomy Telemetry (`GET /v1/admin/roi`).
//! Aggregates aggregate counts, dollar spend, compiled zero-LLM workflow ratios,
//! and approval-rule autonomy rates strictly from metadata without reading or
//! returning any user prompts, emails, task text, or secrets.

use super::people::refuse;
use crate::kernel::Kernel;
use crate::state::Status;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const DEFAULT_MINUTES_SAVED_PER_TASK: f64 = 12.0;
pub const DEFAULT_MINUTES_SAVED_PER_WORKFLOW: f64 = 20.0;
pub const DEFAULT_HOURLY_RATE_USD: f64 = 65.0;
pub const MIN_MINUTES_SAVED: f64 = 0.5;
pub const MAX_MINUTES_SAVED: f64 = 240.0;
pub const MIN_HOURLY_RATE_USD: f64 = 0.0;
pub const MAX_HOURLY_RATE_USD: f64 = 1000.0;
const MINUTES_PER_HOUR: f64 = 60.0;
const PERCENT_SCALE: f64 = 100.0;
const MILLIS_PER_SECOND: f64 = 1000.0;

#[derive(Clone, Debug, Deserialize, Default)]
pub struct RoiQuery {
    #[serde(default)]
    pub month: Option<String>,
    #[serde(default)]
    pub hourly_rate_usd: Option<f64>,
    #[serde(default)]
    pub minutes_per_task: Option<f64>,
    #[serde(default)]
    pub minutes_per_workflow: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelSpend {
    pub model: String,
    pub usd: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RoiReport {
    pub month: String,
    pub hourly_rate_usd: f64,
    pub minutes_per_task: f64,
    pub minutes_per_workflow: f64,
    pub completed_tasks: usize,
    pub failed_tasks: usize,
    pub cancelled_tasks: usize,
    pub scheduled_completed_tasks: usize,
    pub active_people: usize,
    pub total_actions: u64,
    pub total_model_calls: u64,
    pub aux_model_calls: u64,
    pub workflow_runs_total: usize,
    pub workflow_runs_completed: usize,
    pub workflow_steps_completed: usize,
    pub workflow_zero_llm_steps: usize,
    pub workflow_llm_steps: usize,
    pub workflow_zero_llm_pct: f64,
    pub workflow_saved_count: usize,
    pub actions_auto_allowed: usize,
    pub actions_asked: usize,
    pub actions_denied: usize,
    pub autonomy_rate_pct: f64,
    pub active_person_rules: usize,
    pub person_rule_uses: u64,
    pub active_workspace_rules: usize,
    pub approvals_decided: usize,
    pub avg_approval_seconds: Option<f64>,
    pub spend_usd: f64,
    pub cost_per_completed_task_usd: Option<f64>,
    pub by_model: Vec<ModelSpend>,
    pub channel_bindings: BTreeMap<String, usize>,
    pub channel_approvals_decided: usize,
    pub web_push_subscriptions: usize,
    pub estimated_hours_saved: f64,
    pub estimated_value_usd: f64,
    pub net_roi_multiple: Option<f64>,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_hit_ratio_pct: f64,
    #[serde(default)]
    pub objectives_total: usize,
    #[serde(default)]
    pub objectives_completed: usize,
    #[serde(default)]
    pub objectives_autonomous_completed: usize,
    #[serde(default)]
    pub ecr_pct: f64,
    #[serde(default)]
    pub false_stop_rate_pct: f64,
    #[serde(default)]
    pub avg_intervention_minutes_per_completed: Option<f64>,
}

pub(super) fn routes() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/admin/roi", get(roi_overview))
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn check_range(name: &str, value: f64, min: f64, max: f64) -> Result<f64, String> {
    if !value.is_finite() || value < min || value > max {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(value)
}

/// Pure aggregate projection of business ROI and autonomy signals for `month` (`YYYY-MM`).
pub fn compute(k: &Kernel, month: &str, hourly_rate_usd: f64, minutes_per_task: f64, minutes_per_workflow: f64) -> Option<RoiReport> {
    let (start, end) = crate::spend::month::bounds(month)?;

    Some(k.read(|s| {
        let mut completed_tasks = 0usize;
        let mut failed_tasks = 0usize;
        let mut cancelled_tasks = 0usize;
        let mut scheduled_completed_tasks = 0usize;
        let mut active_people: BTreeSet<&str> = BTreeSet::new();
        let mut total_actions = 0u64;
        let mut total_model_calls = 0u64;
        let mut aux_model_calls = 0u64;

        let mut workflow_runs_total = 0usize;
        let mut workflow_runs_completed = 0usize;
        let mut workflow_steps_completed = 0usize;
        let mut workflow_zero_llm_steps = 0usize;
        let mut workflow_llm_steps = 0usize;

        let mut actions_auto_allowed = 0usize;
        let mut actions_asked = 0usize;
        let mut actions_denied = 0usize;

        for t in s.tasks.values() {
            if t.background() || t.created_at < start || t.created_at >= end {
                continue;
            }
            active_people.insert(t.person.as_str());
            if let Some(r) = s.runs.get(&t.run_id) {
                match r.status {
                    Status::Completed => {
                        completed_tasks += 1;
                        if t.schedule.is_some() {
                            scheduled_completed_tasks += 1;
                        }
                    }
                    Status::Failed => failed_tasks += 1,
                    Status::Cancelled => cancelled_tasks += 1,
                    Status::Running | Status::Suspended => {}
                }
                total_actions = total_actions.saturating_add(u64::from(r.actions));
                total_model_calls = total_model_calls.saturating_add(u64::from(r.model_calls));
                aux_model_calls = aux_model_calls.saturating_add(u64::from(r.aux_calls));

                for d in &r.decisions {
                    match d.outcome.as_str() {
                        "allow" | "auto_allow" => actions_auto_allowed += 1,
                        "ask" | "stage" => actions_asked += 1,
                        "deny" | "block" => actions_denied += 1,
                        _ => {}
                    }
                }

                if let Some(wf) = s.workflows.runs.get(&r.id) {
                    workflow_runs_total += 1;
                    if wf.completed || r.status == Status::Completed {
                        workflow_runs_completed += 1;
                    }
                    for cp in wf.steps.values() {
                        if cp.completed && !cp.skipped {
                            workflow_steps_completed += 1;
                            if cp.llm_used {
                                workflow_llm_steps += 1;
                            } else {
                                workflow_zero_llm_steps += 1;
                            }
                        }
                    }
                }
            }
        }

        let workflow_zero_llm_pct = if workflow_steps_completed > 0 { round2(PERCENT_SCALE * (workflow_zero_llm_steps as f64) / (workflow_steps_completed as f64)) } else { 0.0 };
        let workflow_saved_count = s.workflows.saved.len();

        let decision_denom = actions_auto_allowed + actions_asked;
        let autonomy_rate_pct = if decision_denom > 0 {
            round2(PERCENT_SCALE * (actions_auto_allowed as f64) / (decision_denom as f64))
        } else if completed_tasks > 0 && actions_asked == 0 {
            PERCENT_SCALE
        } else {
            0.0
        };

        let (active_person_rules, person_rule_uses) = s.rules.count_live();
        let active_workspace_rules = s.org.admin().rules.len();

        let mut approvals_decided = 0usize;
        let mut timed_approvals = 0usize;
        let mut approval_wait_secs = 0.0f64;
        for item in s.inbox.items().values() {
            if item.created_at < start || item.created_at >= end {
                continue;
            }
            if item.kind != "approval" && item.kind != "workflow_gate" {
                continue;
            }
            let Some(res) = &item.resolution else {
                continue;
            };
            if res.0 == "superseded" {
                continue;
            }
            approvals_decided += 1;
            if let Some(resolved_at) = s.inbox.items_resolved_at().get(&item.id) {
                let secs = resolved_at.signed_duration_since(item.created_at).num_milliseconds().max(0) as f64 / MILLIS_PER_SECOND;
                approval_wait_secs += secs;
                timed_approvals += 1;
            }
        }
        let avg_approval_seconds = (timed_approvals > 0).then(|| round2(approval_wait_secs / (timed_approvals as f64)));

        let spent = crate::spend::month::spent(s, month);
        let spend_usd = round2(spent.total_usd);
        let cost_per_completed_task_usd = (completed_tasks > 0).then(|| round4(spent.total_usd / (completed_tasks as f64)));

        let mut by_model: Vec<ModelSpend> = spent.by_model.into_iter().map(|(model, usd)| ModelSpend { model, usd: round4(usd) }).collect();
        by_model.sort_by(|a, b| b.usd.total_cmp(&a.usd).then_with(|| a.model.cmp(&b.model)));

        let channel_bindings = s.channels.binding_counts_by_channel();
        let channel_approvals_decided = s.channels.answered_count();
        let web_push_subscriptions = s.web_push.active_subscription_count();

        let non_workflow_completed = completed_tasks.saturating_sub(workflow_runs_completed);
        let raw_hours = (non_workflow_completed as f64 * minutes_per_task + workflow_runs_completed as f64 * minutes_per_workflow) / MINUTES_PER_HOUR;
        let estimated_hours_saved = round2(raw_hours);
        let estimated_value_usd = round2(raw_hours * hourly_rate_usd);
        let net_roi_multiple = (spent.total_usd > 0.0).then(|| round2(estimated_value_usd / spent.total_usd));
        let is_state_change = |tool: &str| crate::boundary::facts(k, tool).is_some_and(|f| f.risk.changes_state());
        let win = crate::telemetry::aggregate_for_window_with(s, start, end, Utc::now(), &is_state_change);

        RoiReport {
            month: month.to_string(),
            hourly_rate_usd,
            minutes_per_task,
            minutes_per_workflow,
            completed_tasks,
            failed_tasks,
            cancelled_tasks,
            scheduled_completed_tasks,
            active_people: active_people.len(),
            total_actions,
            total_model_calls,
            aux_model_calls,
            workflow_runs_total,
            workflow_runs_completed,
            workflow_steps_completed,
            workflow_zero_llm_steps,
            workflow_llm_steps,
            workflow_zero_llm_pct,
            workflow_saved_count,
            actions_auto_allowed,
            actions_asked,
            actions_denied,
            autonomy_rate_pct,
            active_person_rules,
            person_rule_uses,
            active_workspace_rules,
            approvals_decided,
            avg_approval_seconds,
            spend_usd,
            cost_per_completed_task_usd,
            by_model,
            channel_bindings,
            channel_approvals_decided,
            web_push_subscriptions,
            estimated_hours_saved,
            estimated_value_usd,
            net_roi_multiple,
            cache_read_tokens: win.cache_read_tokens,
            cache_write_tokens: win.cache_write_tokens,
            cache_hit_ratio_pct: win.cache_hit_ratio_pct,
            objectives_total: win.objectives_total,
            objectives_completed: win.objectives_completed,
            objectives_autonomous_completed: win.objectives_autonomous_completed,
            ecr_pct: win.ecr_pct,
            false_stop_rate_pct: win.false_stop_rate_pct,
            avg_intervention_minutes_per_completed: win.avg_intervention_minutes_per_completed,
        }
    }))
}

async fn roi_overview(State(k): State<Arc<Kernel>>, Query(q): Query<RoiQuery>) -> Response {
    let month = q.month.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(|| crate::spend::month::key(Utc::now()));
    let hourly = match check_range("hourly_rate_usd", q.hourly_rate_usd.unwrap_or(DEFAULT_HOURLY_RATE_USD), MIN_HOURLY_RATE_USD, MAX_HOURLY_RATE_USD) {
        Ok(v) => v,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, "invalid", &why),
    };
    let mins_task = match check_range("minutes_per_task", q.minutes_per_task.unwrap_or(DEFAULT_MINUTES_SAVED_PER_TASK), MIN_MINUTES_SAVED, MAX_MINUTES_SAVED) {
        Ok(v) => v,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, "invalid", &why),
    };
    let mins_wf = match check_range("minutes_per_workflow", q.minutes_per_workflow.unwrap_or(DEFAULT_MINUTES_SAVED_PER_WORKFLOW), MIN_MINUTES_SAVED, MAX_MINUTES_SAVED) {
        Ok(v) => v,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, "invalid", &why),
    };
    let Some(report) = compute(&k, &month, hourly, mins_task, mins_wf) else {
        return refuse(StatusCode::BAD_REQUEST, "invalid", "month must be YYYY-MM");
    };
    Json(report).into_response()
}
