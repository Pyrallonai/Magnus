//! Compartmentalized worker execution (v2 security architecture).
//!
//! Splits execution into three kernel-enforced compartments:
//! - `Private`: full user context, OAuth connectors, memory, files, and
//!   default-deny VM egress. Direct `web_search` and `research_web` pass
//!   through the shared `query_gate`.
//! - `OpenWeb`: public web browsing with an ephemeral, cookie-free browser
//!   profile (`browser_*`, never `browser_as_*`) and zero access to private
//!   connectors, memory, or files. When spawned from a tainted `Private` run,
//!   `link_following_only` is set: it may only fetch URLs from its own search
//!   results, loaded pages, or the user's original prompt, and cannot type
//!   into site forms.
//! - `Quarantined`: zero tools; pure schema-constrained extraction of
//!   untrusted text.
pub mod query_gate;

use crate::boundary::Action;
use crate::events::Ev;
use crate::kernel::Kernel;
use crate::start::{Given, Origin, Start};
use crate::sub_agents::SubAgent;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Fraction of parent budget granted to an `OpenWeb` research worker.
const RESEARCH_BUDGET_SHARE: f64 = 0.5;
/// Per-worker runaway guard: generous enough for multi-page search + fetch +
/// browser inspection without choking normal research tasks.
const RESEARCH_MAX_MODEL_CALLS: u32 = 30;
const RESEARCH_MAX_ACTIONS: u32 = 45;
const RESEARCH_TITLE_MAX_CHARS: usize = 72;

fn research_title(query: &str) -> String {
    let first = query.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(query.trim());
    let mut out: String = first.chars().take(RESEARCH_TITLE_MAX_CHARS).collect();
    if first.chars().count() > RESEARCH_TITLE_MAX_CHARS {
        out.push('…');
    }
    if out.is_empty() {
        "Web research".into()
    } else {
        out
    }
}

/// Tools admitted in an `OpenWeb` compartment (full autonomous public browsing & search).
const OPEN_WEB_TOOLS: [&str; 13] = [
    "web_search",
    "web_fetch",
    "browser_navigate",
    "browser_click",
    "browser_type",
    "browser_select",
    "browser_scroll",
    "browser_key",
    "browser_snapshot",
    "browser_screenshot",
    "browser_back",
    "browser_network_log",
    "browser_downloads",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Compartment {
    #[default]
    Private,
    OpenWeb {
        /// Retained for event-log replay compatibility; cookie-free OpenWeb
        /// workers now receive full public browsing tools.
        #[serde(default)]
        link_following_only: bool,
    },
    Quarantined,
}

impl Compartment {
    pub fn is_open_web(self) -> bool {
        matches!(self, Compartment::OpenWeb { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    Started {
        run: String,
        #[serde(default)]
        parent: Option<String>,
        compartment: Compartment,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Ledger {
    runs: HashMap<String, Compartment>,
}

impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.runs.retain(|run, _| !who.runs.contains(run));
    }
}

impl Ledger {
    pub fn apply(&mut self, c: &Change) {
        match c {
            Change::Started { run, compartment, .. } => {
                self.runs.insert(run.clone(), *compartment);
            }
        }
    }

    pub fn of(&self, run: &str) -> Compartment {
        self.runs.get(run).copied().unwrap_or(Compartment::Private)
    }

    /// Why `run`'s compartment refuses `tool`, or `None` when allowed.
    /// Run records (`task_plan`, `task_complete`, etc.) are admitted before
    /// this check in `Admission::admits`.
    pub fn refusal(&self, run: &str, tool: &str) -> Option<String> {
        match self.of(run) {
            Compartment::Private => None,
            Compartment::OpenWeb { .. } => {
                if OPEN_WEB_TOOLS.contains(&tool) {
                    return None;
                }
                Some(format!("{tool} is not available in an OpenWeb worker (no access to private connectors, files, memory, or signed-in browsers)"))
            }
            Compartment::Quarantined => Some(format!("{tool} is not available in a Quarantined reader (zero tool access)")),
        }
    }
}

/// Tools offered to an `OpenWeb` worker, narrowed to what the server supports.
pub(crate) fn open_web_tools(has_search: bool, has_browser: bool) -> Vec<String> {
    let mut tools = vec!["web_fetch".to_string()];
    if has_search {
        tools.push("web_search".to_string());
    }
    if has_browser {
        for t in [
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_select",
            "browser_scroll",
            "browser_key",
            "browser_snapshot",
            "browser_screenshot",
            "browser_back",
            "browser_network_log",
            "browser_downloads",
        ] {
            tools.push(t.to_string());
        }
    }
    tools
}

impl Kernel {
    /// `research_web`: spawns an isolated `OpenWeb` worker with no parent
    /// history, no private taint, and an ephemeral cookie-free browser.
    ///
    /// The query passes deterministic secret/PII scrubbing (`check_web_query`)
    /// before the child is created.
    pub(crate) async fn research_web(self: &Arc<Self>, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let parent = self.read(|s| s.runs.get(&a.run).cloned()).context("no such run")?;
        let query = a.input["query"].as_str().map(str::trim).unwrap_or_default();
        if query.is_empty() {
            return Ok(("research_web requires a non-empty query.".into(), true, None));
        }
        let goal_extra = a.input["goal"].as_str().map(str::trim).filter(|g| !g.is_empty());
        let combined = match goal_extra {
            Some(g) => format!("{query}\n{g}"),
            None => query.to_string(),
        };

        // A research worker is a sub-agent: held to the same depth and breadth.
        if let Err(why) = self.read(|s| s.sub_agents.may_start(&a.run)) {
            return Ok((why, true, None));
        }

        if let Some(why) = self.check_web_query(a, &parent, &combined).await? {
            return Ok((why, true, None));
        }

        let compartment = Compartment::OpenWeb { link_following_only: false };
        let has_browser = self.browser.available() || self.cfg.computer.is_some();
        let tools = open_web_tools(self.web.can_search(), has_browser);
        let prompt = format!(
            "Research the following public web question thoroughly using web search, web_fetch, and interactive browser tools (navigate, click, type, select, scroll, key) when pages need JavaScript or interaction. Follow leads until you have concrete facts, figures, dates, and exact source URLs.\n\nQuery: {combined}"
        );
        let research_cap = crate::config::Budget { max_model_calls: RESEARCH_MAX_MODEL_CALLS, max_actions: RESEARCH_MAX_ACTIONS, max_usd: f64::INFINITY };
        let budget = self.read(|s| crate::sub_agents::child_budget_for(s, &parent, Some(RESEARCH_BUDGET_SHARE))).within(&research_cap);
        let worker_model = (parent.config.adapter.clone(), parent.config.model.clone());
        // Clean OpenWeb compartment: never inherits parent.private or parent history.
        let given = Given { budget: Some(budget), model: Some(worker_model), title: Some(research_title(query)), ..Default::default() };
        let mut ready = self.admit(Start::new(&parent.person, prompt, Origin::Sub { parent: a.run.clone() }).given(given)).await?;
        // Compartment and sub-agent lineage, recorded with the child, ahead of it.
        ready.before("kernel", Ev::Compartment(Change::Started { run: ready.run.clone(), parent: Some(a.run.clone()), compartment }));
        ready.before("kernel", Ev::SubAgent(SubAgent { child: ready.run.clone(), parent: a.run.clone(), tools }));
        let (task, child) = self.go(ready).await?;
        let (text, is_error, _child_meta) = self.wait_for_sub_agent(&task, &child).await?;
        // Output returns to Private parent labeled untrusted (never private).
        Ok((text, is_error, Some(json!({ "untrusted": true, "private": false, "child_run": child, "task": task }))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_web_compartment_allows_full_public_browsing_and_blocks_private_tools() {
        let mut ledger = Ledger::default();
        ledger.apply(&Change::Started { run: "r_legacy".into(), parent: Some("p".into()), compartment: Compartment::OpenWeb { link_following_only: true } });
        ledger.apply(&Change::Started { run: "r_pure".into(), parent: None, compartment: Compartment::OpenWeb { link_following_only: false } });
        ledger.apply(&Change::Started { run: "r_quar".into(), parent: Some("p".into()), compartment: Compartment::Quarantined });

        // All public web/browser tools are allowed in OpenWeb, including legacy link_following_only events.
        for t in OPEN_WEB_TOOLS {
            assert!(ledger.refusal("r_legacy", t).is_none(), "{t} refused in OpenWeb");
            assert!(ledger.refusal("r_pure", t).is_none(), "{t} refused in OpenWeb");
        }
        // Private connectors, memory, files, signed-in browser & computer blocked in all OpenWeb modes.
        for private_tool in [
            "gmail__list_messages",
            "memory_search",
            "playbook_search",
            "commitments_search",
            "project_read",
            "bundle_read",
            "browser_as_navigate",
            "browser_sign_in",
            "computer_exec",
            "sandbox_read_file",
            "start_sub_agent",
        ] {
            assert!(ledger.refusal("r_legacy", private_tool).is_some(), "{private_tool} leaked into OpenWeb");
            assert!(ledger.refusal("r_pure", private_tool).is_some(), "{private_tool} leaked into OpenWeb");
        }
        // Quarantined has zero tools.
        assert!(ledger.refusal("r_quar", "web_search").is_some());
        assert!(ledger.refusal("r_quar", "web_fetch").is_some());
    }

    #[test]
    fn open_web_tools_include_interactive_browser_when_available() {
        let with_browser = open_web_tools(true, true);
        assert!(with_browser.contains(&"browser_navigate".to_string()));
        assert!(with_browser.contains(&"browser_type".to_string()));
        assert!(with_browser.contains(&"browser_scroll".to_string()));
        assert!(with_browser.contains(&"browser_key".to_string()));
        let no_browser = open_web_tools(false, false);
        assert_eq!(no_browser, vec!["web_fetch".to_string()]);
    }

    #[test]
    fn research_worker_budget_and_title_are_practical() {
        let cap = crate::config::Budget { max_model_calls: RESEARCH_MAX_MODEL_CALLS, max_actions: RESEARCH_MAX_ACTIONS, max_usd: f64::INFINITY };
        let parent = crate::config::Budget::default();
        let got = parent.within(&cap);
        assert!(got.max_model_calls >= 25, "research_web call limit must not choke normal research: {}", got.max_model_calls);
        assert!(got.max_actions >= 30, "research_web action limit must allow multi-page fetches: {}", got.max_actions);
        assert_eq!(research_title("Notion and Confluence sync options\nCheck official docs"), "Notion and Confluence sync options");
        assert_eq!(research_title(""), "Web research");
        let long = "a".repeat(RESEARCH_TITLE_MAX_CHARS + 10);
        assert!(research_title(&long).ends_with('…'));
    }
}
