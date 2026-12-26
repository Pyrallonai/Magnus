//! Historical `Thresholds` config struct preserved ONLY for replaying past
//! `RunConfig` events from the log. Live whole-run `when_lost` suspension,
//! context cuts, and model escalation are retired and replaced by per-operation
//! limits (`run/operation_limits.rs`, Change 3).

use serde::Deserialize;

#[derive(Deserialize, Clone, Debug, serde::Serialize, PartialEq)]
pub struct Thresholds {
    #[serde(default = "action_observation")]
    pub action_observation: usize,
    #[serde(default = "action_error")]
    pub action_error: usize,
    #[serde(default = "monologue")]
    pub monologue: usize,
    #[serde(default = "alternating")]
    pub alternating_pattern: usize,
}

fn action_observation() -> usize {
    4
}
fn action_error() -> usize {
    3
}
fn monologue() -> usize {
    3
}
fn alternating() -> usize {
    6
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds { action_observation: action_observation(), action_error: action_error(), monologue: monologue(), alternating_pattern: alternating() }
    }
}
