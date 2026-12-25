//! Multi-tier model routing with per-endpoint circuit breaking.
//!
//! Maps internal workload classes (`AutoReasoning`, `NanoWorkflow`,
//! `AutoReview`, `MemoryPass`, `SubAgent`, etc.) onto configured `[model]`
//! tiers (`nano` -> `fast` -> `primary`), while preserving strict safety
//! invariants: when `[safety] reviewer_model` or `monitor_model` is set,
//! `AutoReview` stays pinned to that independent model and never silently
//! falls back to a weaker or working model.

use crate::config::{Config, ModelTier};
use magnus_adapter_proto::ErrorClass;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Consecutive transient provider failures before opening an endpoint circuit.
pub(crate) const CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
/// Cooldown window before a tripped endpoint allows a half-open probe.
pub(crate) const CIRCUIT_OPEN_SECS: Duration = Duration::from_secs(60);
/// Hard cap on tracked endpoints to keep memory strictly bounded.
const MAX_CIRCUIT_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskClass {
    InteractiveTurn,
    SubAgent,
    AutoReasoning,
    AutoReview,
    NanoWorkflow,
    MemoryPass,
    EnvelopeExtract,
    KnowledgeExtract,
    SpokenScript,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteTarget {
    pub adapter: String,
    pub model: String,
    pub servers_model: bool,
}

#[derive(Clone, Debug)]
struct CircuitEntry {
    failures: u32,
    open_until: Option<Instant>,
    last_touch: Instant,
}

#[derive(Default, Debug)]
pub struct ModelRouter {
    circuits: Mutex<HashMap<(String, String), CircuitEntry>>,
}

impl ModelRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self, adapter: &str, model: &str) -> bool {
        self.is_open_at(adapter, model, Instant::now())
    }

    pub(crate) fn is_open_at(&self, adapter: &str, model: &str, now: Instant) -> bool {
        let mut guard = self.circuits.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(&(adapter.to_string(), model.to_string())) else {
            return false;
        };
        if let Some(until) = entry.open_until {
            if now < until {
                return true;
            }
            // Cooldown elapsed: transition cleanly to half-open (allow probe).
            entry.open_until = None;
        }
        false
    }

    pub fn record_success(&self, adapter: &str, model: &str) {
        let mut guard = self.circuits.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(adapter.to_string(), model.to_string()));
    }

    pub fn record_failure(&self, adapter: &str, model: &str, class: ErrorClass) {
        self.record_failure_at(adapter, model, class, Instant::now());
    }

    pub(crate) fn record_failure_at(&self, adapter: &str, model: &str, class: ErrorClass, now: Instant) {
        if !matches!(class, ErrorClass::Unavailable | ErrorClass::UsageLimit) {
            return;
        }
        let key = (adapter.to_string(), model.to_string());
        let mut guard = self.circuits.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&key) && guard.len() >= MAX_CIRCUIT_ENTRIES {
            guard.retain(|_, v| v.open_until.is_some_and(|u| now < u));
            if guard.len() >= MAX_CIRCUIT_ENTRIES {
                if let Some(oldest) = guard.iter().min_by_key(|(_, v)| v.last_touch).map(|(k, _)| k.clone()) {
                    guard.remove(&oldest);
                }
            }
        }
        let entry = guard.entry(key).or_insert(CircuitEntry { failures: 0, open_until: None, last_touch: now });
        entry.failures = entry.failures.saturating_add(1);
        entry.last_touch = now;
        if entry.failures >= CIRCUIT_FAILURE_THRESHOLD {
            entry.open_until = Some(now + CIRCUIT_OPEN_SECS);
        }
    }

    /// Resolve the best healthy `(adapter, model)` for `class`, using `off`
    /// (`s.org.providers_off()`) and live circuit health.
    pub(crate) fn resolve(&self, cfg: &Config, off: &BTreeSet<String>, class: TaskClass, run_model: (&str, &str)) -> RouteTarget {
        self.resolve_at(cfg, off, class, run_model, Instant::now())
    }

    pub(crate) fn resolve_at(&self, cfg: &Config, off: &BTreeSet<String>, class: TaskClass, run_model: (&str, &str), now: Instant) -> RouteTarget {
        if class == TaskClass::AutoReview {
            if let Some((a, m)) = cfg.safety.independent_reviewer() {
                // Independent safety review never downgrades to the working model or fast tier.
                return RouteTarget { adapter: a.to_string(), model: m.to_string(), servers_model: true };
            }
        }

        let candidates = self.candidates_for(cfg, class, run_model);
        if let Some(healthy) = candidates.iter().find(|c| !off.contains(&c.adapter) && !self.is_open_at(&c.adapter, &c.model, now)) {
            return healthy.clone();
        }
        if let Some(enabled) = candidates.iter().find(|c| !off.contains(&c.adapter)) {
            return enabled.clone();
        }
        candidates.into_iter().last().unwrap_or_else(|| RouteTarget { adapter: run_model.0.to_string(), model: run_model.1.to_string(), servers_model: false })
    }

    fn candidates_for(&self, cfg: &Config, class: TaskClass, run_model: (&str, &str)) -> Vec<RouteTarget> {
        let mut out = Vec::new();
        let mut push_unique = |adapter: String, model: String, servers_model: bool| {
            if !adapter.is_empty() && !model.is_empty() && !out.iter().any(|c: &RouteTarget| c.adapter == adapter && c.model == model) {
                out.push(RouteTarget { adapter, model, servers_model });
            }
        };

        let tiers: &[ModelTier] = match class {
            TaskClass::InteractiveTurn => &[],
            TaskClass::SubAgent | TaskClass::AutoReview | TaskClass::KnowledgeExtract | TaskClass::SpokenScript => &[ModelTier::Fast, ModelTier::Local],
            TaskClass::AutoReasoning | TaskClass::NanoWorkflow | TaskClass::MemoryPass | TaskClass::EnvelopeExtract => &[ModelTier::Nano, ModelTier::Fast, ModelTier::Local],
        };
        for tier in tiers {
            if let Some((a, m)) = cfg.model.tier_model(*tier) {
                push_unique(a, m, true);
            }
        }
        push_unique(run_model.0.to_string(), run_model.1.to_string(), false);
        out
    }

    /// Pick the next healthy fallback after `idx` from `fallbacks`, skipping any
    /// disabled provider or open circuit; if every remaining allowed fallback is
    /// tripped, still returns the next allowed one so recovery stays possible.
    pub(crate) fn fallback_after(
        &self,
        fallbacks: &[String],
        allowed: &Option<BTreeSet<String>>,
        off: &BTreeSet<String>,
        active: (&str, &str),
        idx: &mut usize,
    ) -> Option<(String, String)> {
        let start = *idx;
        let mut probe = start;
        while let Some(entry) = fallbacks.get(probe) {
            probe += 1;
            let Some(parsed) = crate::config::ModelRef::parse(entry).ok() else { continue };
            let pair = (parsed.adapter.as_str(), parsed.model.as_str());
            if pair != active && crate::spend::access::usable(allowed, off, pair.0, pair.1) && !self.is_open(pair.0, pair.1) {
                *idx = probe;
                return Some(parsed.into_pair());
            }
        }
        *idx = start;
        crate::spend::paid::fallback_after(fallbacks, allowed, off, active, idx)
    }
}

impl crate::kernel::Kernel {
    /// Resolve the healthiest model target for `class` respecting disabled providers
    /// and endpoint circuit breakers.
    pub(crate) fn route_for(&self, class: TaskClass, run_model: (&str, &str)) -> RouteTarget {
        let off = self.read(|s| s.org.providers_off().clone());
        self.router.resolve(&self.cfg, &off, class, run_model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legal::TEST_CONFIG as LEGAL;

    fn test_config(extra_model: &str, extra_safety: &str) -> Config {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("magnus.toml");
        let text = format!(
            "[server]\nstate_dir = \"/s\"\nlisten = \"127.0.0.1:0\"\n[database]\nurl = \"postgres://x\"\n[model]\nadapter = \"anthropic\"\nname = \"claude-opus-4-6\"\nmax_tokens = 16000\n{extra_model}\n{LEGAL}{extra_safety}"
        );
        std::fs::write(&p, text).unwrap();
        Config::load(&p).unwrap()
    }

    #[test]
    fn resolves_nano_fast_and_independent_reviewer_priorities() {
        let cfg = test_config(
            "fast = \"gemini/gemini-2.5-flash\"\nnano = \"gemini/gemini-2.5-flash-lite\"\nlocal = \"vllm/qwen-7b\"\n",
            "[safety]\nreviewer_model = \"openai/gpt-5-mini\"\n",
        );
        let router = ModelRouter::new();
        let off = BTreeSet::new();
        let primary = ("anthropic", "claude-opus-4-6");

        let interactive = router.resolve(&cfg, &off, TaskClass::InteractiveTurn, primary);
        assert_eq!((interactive.adapter.as_str(), interactive.model.as_str(), interactive.servers_model), ("anthropic", "claude-opus-4-6", false));

        let nano = router.resolve(&cfg, &off, TaskClass::NanoWorkflow, primary);
        assert_eq!((nano.adapter.as_str(), nano.model.as_str(), nano.servers_model), ("gemini", "gemini-2.5-flash-lite", true));

        let sub = router.resolve(&cfg, &off, TaskClass::SubAgent, primary);
        assert_eq!((sub.adapter.as_str(), sub.model.as_str(), sub.servers_model), ("gemini", "gemini-2.5-flash", true));

        let rev = router.resolve(&cfg, &off, TaskClass::AutoReview, primary);
        assert_eq!((rev.adapter.as_str(), rev.model.as_str(), rev.servers_model), ("openai", "gpt-5-mini", true));

        // Even if the independent reviewer circuit trips, AutoReview stays pinned (never weakens isolation).
        let now = Instant::now();
        for _ in 0..CIRCUIT_FAILURE_THRESHOLD {
            router.record_failure_at("openai", "gpt-5-mini", ErrorClass::Unavailable, now);
        }
        let rev2 = router.resolve_at(&cfg, &off, TaskClass::AutoReview, primary, now);
        assert_eq!((rev2.adapter.as_str(), rev2.model.as_str()), ("openai", "gpt-5-mini"));
    }

    #[test]
    fn circuit_breaker_opens_on_transient_errors_and_recovers_after_cooldown() {
        let cfg = test_config("fast = \"gemini/gemini-2.5-flash\"\nnano = \"gemini/gemini-2.5-flash-lite\"\n", "");
        let router = ModelRouter::new();
        let off = BTreeSet::new();
        let primary = ("anthropic", "claude-opus-4-6");
        let t0 = Instant::now();

        // InvalidRequest/Malformed never trip the circuit breaker.
        for _ in 0..5 {
            router.record_failure_at("gemini", "gemini-2.5-flash-lite", ErrorClass::InvalidRequest, t0);
            router.record_failure_at("gemini", "gemini-2.5-flash-lite", ErrorClass::Malformed, t0);
        }
        assert!(!router.is_open_at("gemini", "gemini-2.5-flash-lite", t0));

        for _ in 0..CIRCUIT_FAILURE_THRESHOLD {
            router.record_failure_at("gemini", "gemini-2.5-flash-lite", ErrorClass::Unavailable, t0);
        }
        assert!(router.is_open_at("gemini", "gemini-2.5-flash-lite", t0));

        // Nano circuit open -> seamlessly fails over to fast tier.
        let routed = router.resolve_at(&cfg, &off, TaskClass::AutoReasoning, primary, t0);
        assert_eq!((routed.adapter.as_str(), routed.model.as_str()), ("gemini", "gemini-2.5-flash"));

        // After cooldown, half-open allows probing nano again and success closes it.
        let after = t0 + CIRCUIT_OPEN_SECS + Duration::from_secs(1);
        let probe = router.resolve_at(&cfg, &off, TaskClass::AutoReasoning, primary, after);
        assert_eq!((probe.adapter.as_str(), probe.model.as_str()), ("gemini", "gemini-2.5-flash-lite"));
        router.record_success("gemini", "gemini-2.5-flash-lite");
        assert!(!router.is_open_at("gemini", "gemini-2.5-flash-lite", after));
    }
}
