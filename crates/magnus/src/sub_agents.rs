//! Sub-agents: child runs with their own context, a goal and a share of the
//! parent's budget. A child carries its parent's authority (owner,
//! 2026-11-10): the grant, the confirmed scope (a schedule's too), the
//! project, the requester and the approvals given to the parent's task,
//! looked up through its parents wherever they are checked. It needs no
//! grant of its own; the parent only narrows it, by naming a subset of its
//! own tools. Its spend is the parent's, and its reading taints the parent.
use crate::boundary::Action;
use crate::config::Budget;
use crate::kernel::Kernel;
use crate::start::{Given, Origin, Start};
use crate::state::{Run, State, Task};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod batch;
mod findings;
mod waiting;
pub(crate) use findings::render_deliverable;
pub(crate) use waiting::OWN_CHILD_WAIT;

pub(crate) const MAX_DEPTH: usize = 3;
/// The most sub-agents one run may start, so a tree is bounded in breadth
/// as in depth (decisions/2026-11-23-a-sub-agent-tree-shares-its-limits.md).
pub(crate) const MAX_CHILDREN_PER_RUN: usize = 8;
const MAX_CHILD_SHARE: f64 = 0.50;
const DEFAULT_CHILD_SHARE: f64 = 0.40;
const CHILD_WAIT_SECS: Duration = Duration::from_secs(30 * 60);
const CHILD_POLL_MS: Duration = Duration::from_millis(250);

/// Recorded with the child, so its limits outlive the parent's tool call.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SubAgent {
    pub child: String,
    pub parent: String,
    /// The tools it may use; empty means the parent's own.
    pub tools: Vec<String>,
}

#[derive(Default, Clone, Debug)]
pub struct Ledger {
    children: BTreeMap<String, SubAgent>,
    /// The children in the order they were started.
    started: Vec<String>,
    /// Children grouped by parent run ID in start order.
    by_parent: HashMap<String, Vec<String>>,
}

/// The sub-agents of their runs.
impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.children.retain(|child, s| !who.runs.contains(child) && !who.runs.contains(&s.parent));
        let children = &self.children;
        self.started.retain(|c| children.contains_key(c));
        self.by_parent.retain(|parent, kids| {
            if who.runs.contains(parent) {
                return false;
            }
            kids.retain(|c| children.contains_key(c));
            !kids.is_empty()
        });
    }
}

impl Ledger {
    pub fn apply(&mut self, s: &SubAgent) {
        match self.children.insert(s.child.clone(), s.clone()) {
            None => {
                self.started.push(s.child.clone());
                self.by_parent.entry(s.parent.clone()).or_default().push(s.child.clone());
            }
            Some(old) if old.parent != s.parent => {
                if let Some(prev) = self.by_parent.get_mut(&old.parent) {
                    prev.retain(|c| c != &s.child);
                    if prev.is_empty() {
                        self.by_parent.remove(&old.parent);
                    }
                }
                self.by_parent.entry(s.parent.clone()).or_default().push(s.child.clone());
            }
            Some(_) => {}
        }
    }

    pub fn get(&self, child: &str) -> Option<&SubAgent> {
        self.children.get(child)
    }

    fn depth(&self, run: &str) -> usize {
        let mut depth = 0;
        let mut at = run;
        while let Some(s) = self.children.get(at) {
            depth += 1;
            at = &s.parent;
            if depth > MAX_DEPTH {
                break;
            }
        }
        depth
    }

    /// Why `run` may start no more sub-agents, if so: it is nested as deep
    /// as a sub-agent may be, or has started as many as one run may.
    pub fn may_start(&self, run: &str) -> std::result::Result<(), String> {
        self.room(run).map(|_| ())
    }

    /// How many more sub-agents `run` may start, or why it may start none.
    pub fn room(&self, run: &str) -> std::result::Result<usize, String> {
        if self.depth(run) >= MAX_DEPTH {
            return Err("Sub-agents cannot be nested this deeply.".to_string());
        }
        let started = self.by_parent.get(run).map_or(0, Vec::len);
        if started >= MAX_CHILDREN_PER_RUN {
            return Err(format!("This run has started {started} sub-agents, the most one run may start. Finish the work with them or yourself."));
        }
        Ok(MAX_CHILDREN_PER_RUN - started)
    }

    /// The run at the top of a sub-agent's parents; None for a run that is
    /// no sub-agent.
    pub fn top(&self, run: &str) -> Option<String> {
        let mut at = &self.children.get(run)?.parent;
        for _ in 0..MAX_DEPTH {
            match self.children.get(at) {
                Some(s) => at = &s.parent,
                None => break,
            }
        }
        Some(at.clone())
    }

    /// The runs above a sub-agent, its parent first, up to the top; none
    /// for a run that is no sub-agent.
    pub fn above(&self, run: &str) -> Vec<String> {
        let mut out = vec![];
        let mut at = run;
        while let Some(s) = self.children.get(at) {
            out.push(s.parent.clone());
            if out.len() > MAX_DEPTH {
                break;
            }
            at = &s.parent;
        }
        out
    }

    /// Every sub-agent below a run, each after its parent, with its depth
    /// (1 for the run's own), in the order they were started.
    pub fn below(&self, run: &str) -> Vec<(usize, SubAgent)> {
        let mut out = vec![];
        let mut stack: Vec<(usize, &str)> = vec![(0, run)];
        while let Some((depth, at)) = stack.pop() {
            if depth > MAX_DEPTH {
                continue;
            }
            if let Some(kids) = self.by_parent.get(at) {
                for c in kids.iter().rev() {
                    if self.children.contains_key(c.as_str()) {
                        stack.push((depth + 1, c.as_str()));
                    }
                }
            }
            if depth > 0 {
                if let Some(s) = self.children.get(at) {
                    out.push((depth, s.clone()));
                }
            }
        }
        out
    }

    /// Count active sub-agents below `run` without cloning `SubAgent` records.
    pub fn active_below_count(&self, run: &str, mut is_active: impl FnMut(&str) -> bool) -> usize {
        let mut count = 0usize;
        let mut stack: Vec<(usize, &str)> = vec![(0, run)];
        while let Some((depth, at)) = stack.pop() {
            if depth > MAX_DEPTH {
                continue;
            }
            if let Some(kids) = self.by_parent.get(at) {
                for c in kids.iter().rev() {
                    if self.children.contains_key(c.as_str()) {
                        stack.push((depth + 1, c.as_str()));
                    }
                }
            }
            if depth > 0 && is_active(at) {
                count += 1;
            }
        }
        count
    }

    /// Why a sub-agent may not use this tool, if so: its own limit and every
    /// limit above it. A sub-agent given a tool of several actions is given
    /// each of its actions' tools.
    pub fn refusal(&self, run: &str, tool: &str) -> Option<String> {
        let mut at = run;
        for _ in 0..=MAX_DEPTH {
            let s = self.children.get(at)?;
            let merged = crate::tool_registry::actions::merged_of(tool).map(|m| m.name);
            if !s.tools.is_empty() && !s.tools.iter().any(|t| t == tool || Some(t.as_str()) == merged) {
                return Some(format!("this sub-agent was not given {tool}"));
            }
            at = &s.parent;
        }
        None
    }
}

/// A refusal is the kernel's own sentence: no sub-agent ran, so nothing was
/// read and the parent takes on no taint.
fn refused(text: String) -> (String, bool, Option<Value>) {
    (text, true, Some(json!({ "untrusted": false, "private": false })))
}

/// A share of what is left of the parent's budget, however it was asked
/// for: of its dollars, actions and model calls, each counted with its
/// sub-agents' (`spend::tree`), since the child's use is the parent's too.
pub(crate) fn child_budget_for(s: &State, parent: &Run, share: Option<f64>) -> Budget {
    child_budget(&parent.config.budget, crate::spend::tree::used(s, &parent.id), parent.spent_usd(), share)
}

fn child_budget(parent: &Budget, used: crate::spend::tree::Used, spent_usd: f64, share: Option<f64>) -> Budget {
    let share = share.unwrap_or(DEFAULT_CHILD_SHARE).clamp(0.0, MAX_CHILD_SHARE);
    let left = |max: u32, used: u32| f64::from(max.saturating_sub(used)) * share;
    Budget {
        max_model_calls: (left(parent.max_model_calls, used.steps) as u32).max(1),
        max_actions: (left(parent.max_actions, used.actions) as u32).max(1),
        max_usd: (parent.max_usd - spent_usd).max(0.0) * share,
    }
}

/// Tools retired in spec rev 147: a sub-agent's list that names one still starts.
const RETIRED_TOOLS: &[&str] = &["task_contract", "propose_grant"];

/// Tools that find other tools. A sub-agent is given its tools by name, so
/// a list that names one of these still starts, without it: the finding is
/// the parent's (production, 2026-12-01: two sub-agents were refused for
/// naming `find_tools` beside the tool they needed).
const FINDING_TOOLS: &[&str] = &["find_tools", crate::tool_registry::USE_TOOL];

/// The tools a sub-agent is limited to: the ones the parent named, each one
/// the parent holds and within its own limit; none named, the parent's own
/// limit. `held` is every tool the parent may use; an empty `ceiling` is no
/// limit of its own.
fn narrowed(mut named: Vec<String>, held: &[String], ceiling: Vec<String>) -> std::result::Result<Vec<String>, String> {
    // A retired tool names nothing to hold (spec rev 147): it is dropped,
    // not refused, so a call written before it was retired still starts.
    named.retain(|t| !RETIRED_TOOLS.contains(&t.as_str()) && !FINDING_TOOLS.contains(&t.as_str()));
    if let Some(extra) = named.iter().find(|t| !held.contains(t) || (!ceiling.is_empty() && !ceiling.contains(t))) {
        return Err(format!("{extra} is not a tool you hold, so a sub-agent cannot be given it: it works within your authority, never more."));
    }
    Ok(if named.is_empty() { ceiling } else { named })
}

/// What `start_sub_agent` takes. A call written before 2026-11-10 may carry
/// `grant`: that field is retired and read as nothing, since a sub-agent
/// always works under its parent's grant and no other.
#[derive(Deserialize)]
struct Ask {
    goal: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    budget_share: Option<f64>,
    #[serde(default)]
    background: bool,
}

impl Run {
    /// What the run has spent against its budget: its own calls and its
    /// sub-agents'.
    pub fn spent_usd(&self) -> f64 {
        self.usd + self.sub_usd
    }
}

impl State {
    /// The chat turn a sub-agent works inside: the run at the top of its
    /// parents, when that run is a chat turn.
    pub fn chat_turn_above(&self, run: &str) -> Option<&Run> {
        let top = self.runs.get(&self.sub_agents.top(run)?)?;
        self.tasks.get(&top.task).filter(|t| t.is_chat_turn()).map(|_| top)
    }

    /// Shown in a conversation rather than listed as a task: a chat turn,
    /// and a sub-agent working inside one.
    pub fn in_chat(&self, t: &Task) -> bool {
        t.is_chat_turn() || self.chat_turn_above(&t.run_id).is_some()
    }

    /// Listed among a person's tasks: what they asked for, never a chat
    /// turn nor a sub-agent. A sub-agent is a child run of the task that
    /// started it (spec, Sub-agents) and is shown inside that task, so one
    /// request is one task however many children it starts.
    pub fn listed(&self, t: &Task) -> bool {
        !t.is_chat_turn() && self.sub_agents.get(&t.run_id).is_none()
    }

    /// The task whose authority a run acts under: the top run's, itself
    /// when it is no sub-agent. A sub-agent carries its grant, confirmed
    /// scope (a schedule's too), project and requester, and is background
    /// work when it is.
    pub fn authority(&self, run: &str) -> Option<&Task> {
        let top = self.sub_agents.top(run).unwrap_or_else(|| run.to_string());
        self.runs.get(&top).and_then(|r| self.tasks.get(&r.task))
    }

    /// A run's task as its authority stands: its own, with the grant,
    /// schedule and project of the run at the top of its parents.
    pub fn with_authority(&self, run: &str) -> Option<Task> {
        let mut t = self.runs.get(run).and_then(|r| self.tasks.get(&r.task)).cloned()?;
        let top = self.authority(run);
        t.grant = top.and_then(|a| a.grant.clone());
        t.schedule = top.and_then(|a| a.schedule.clone());
        t.project = top.and_then(|a| a.project.clone());
        Some(t)
    }

    /// The tasks whose approvals hold for a run: its own, then each
    /// parent's. An approval the parent got covers the same action here.
    pub fn lineage(&self, run: &str) -> Vec<String> {
        let mut out = vec![];
        let mut at = run.to_string();
        for _ in 0..=MAX_DEPTH {
            out.extend(self.runs.get(&at).map(|r| r.task.clone()));
            match self.sub_agents.get(&at) {
                Some(s) => at = s.parent.clone(),
                None => break,
            }
        }
        out
    }

    /// A model call's cost: charged to the grant the run acts under (#280),
    /// and to every run above it, whose budget it spends too.
    pub(crate) fn charge(&mut self, run: &str, at: DateTime<Utc>, usd: f64) {
        let grant = self.authority(run).and_then(|t| t.grant.clone());
        if let Some(g) = grant {
            self.arrangements.charge_grant(&g, at, usd);
        }
        let mut below = run.to_string();
        for _ in 0..MAX_DEPTH {
            let Some(parent) = self.sub_agents.get(&below).map(|s| s.parent.clone()) else { break };
            if let Some(r) = self.runs.get_mut(&parent) {
                r.sub_usd += usd;
            }
            below = parent;
        }
    }

    /// The run whose person's words a run acts on, for its requester: the
    /// top of its parents. A sub-agent's goal is its parent model's words,
    /// never the person's; one whose top run is gone has no one's words.
    pub fn requester_run(&self, run: &Run) -> Run {
        match self.sub_agents.top(&run.id) {
            None => Some(run.clone()),
            Some(top) => self.runs.get(&top).cloned(),
        }
        .unwrap_or_else(|| Run { task: String::new(), ..run.clone() })
    }
}

impl Kernel {
    /// `State::requester_run`.
    pub(crate) fn requester_run(&self, run: &Run) -> Run {
        self.read(|s| s.requester_run(run))
    }

    pub(crate) async fn prepare_sub_agent(self: &Arc<Self>, a: &Action) -> Result<std::result::Result<(crate::start::Ready, bool), String>> {
        let parent = self.read(|s| s.runs.get(&a.run).cloned()).context("no such run")?;
        let ask: Ask = serde_json::from_value(a.input.clone()).context("goal is required")?;
        if let Err(why) = self.read(|s| s.sub_agents.may_start(&a.run)) {
            return Ok(Err(why));
        }
        // Never a tool the parent lacks, nor one outside its own limit.
        let held: Vec<String> = self.every_tool_for(&parent).await.into_iter().map(|t| t.name).collect();
        let ceiling = self.read(|s| s.sub_agents.get(&a.run).map(|p| p.tools.clone())).unwrap_or_default();
        let tools = match narrowed(ask.tools, &held, ceiling) {
            Ok(t) => t,
            Err(why) => return Ok(Err(why)),
        };
        // The scope the person confirmed for the top run is said to the
        // child as it was to the parent. Its grant, schedule and project
        // are looked up through its parents wherever they are checked.
        let top = self.read(|s| s.authority(&a.run).cloned());
        let scope = match &top {
            Some(t) => self.words_of(&t.person, t.seq).await?.opt(t.seq, "scope"),
            None => None,
        };
        // What the parent has read comes along in the goal it writes.
        let taint = crate::tools::Label { untrusted: parent.untrusted, private: parent.private };
        let given = Given {
            label: (taint.untrusted || taint.private).then_some(taint),
            budget: Some(self.read(|s| child_budget_for(s, &parent, ask.budget_share))),
            model: Some((parent.config.adapter.clone(), parent.config.model.clone())),
            // The parent's level, picked or chosen on Auto (`auto_reasoning`).
            reasoning: parent.reasoning().map(String::from),
            scope,
            ..Default::default()
        };
        let mut ready = self.admit(Start::new(&parent.person, ask.goal, Origin::Sub { parent: a.run.clone() }).given(given)).await?;
        // Recorded with it, ahead of it: its first call already acts within
        // the parent's authority and its own limits.
        ready.before("kernel", crate::events::Ev::SubAgent(SubAgent { child: ready.run.clone(), parent: a.run.clone(), tools }));
        Ok(Ok((ready, ask.background)))
    }

    pub(crate) async fn start_sub_agent(self: &Arc<Self>, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let (ready, background) = match self.prepare_sub_agent(a).await? {
            Ok(pair) => pair,
            Err(why) => return Ok(refused(why)),
        };
        let (task, child) = self.go(ready).await?;
        if background {
            let meta = json!({ "untrusted": false, "private": false, "child_run": child, "task": task, "background": true });
            return Ok((format!("Started background sub-agent task {task} (run {child}). It is running concurrently."), false, Some(meta)));
        }
        self.wait_for_child(&task, &child).await
    }

    pub(crate) async fn wait_for_sub_agent(&self, task: &str, child: &str) -> Result<(String, bool, Option<Value>)> {
        self.wait_for_child(task, child).await
    }

    async fn wait_for_child(&self, task: &str, child: &str) -> Result<(String, bool, Option<Value>)> {
        let started = Instant::now();
        loop {
            let Some(r) = self.read(|s| s.runs.get(child).cloned()) else { return Err(anyhow!("the sub-agent's run is gone")) };
            if r.status.terminal() || r.status == crate::state::Status::Suspended {
                let taint = json!({ "untrusted": r.untrusted, "private": r.private, "child_run": child, "task": task });
                let text = if r.status.terminal() {
                    findings::format_child_findings(self, &r)
                } else {
                    format!("The sub-agent is waiting on a person, in run {child}. It carries on once they answer, unless this run has ended by then.")
                };
                return Ok((text, r.status == crate::state::Status::Failed, Some(taint)));
            }
            if started.elapsed() > CHILD_WAIT_SECS {
                return Ok((format!("The sub-agent in run {child} is still working."), true, Some(json!({ "untrusted": true, "private": true }))));
            }
            tokio::time::sleep(CHILD_POLL_MS).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(child: &str, parent: &str, tools: &[&str]) -> SubAgent {
        SubAgent { child: child.into(), parent: parent.into(), tools: tools.iter().map(|t| t.to_string()).collect() }
    }

    #[test]
    fn a_limit_above_binds_every_child_below_it() {
        let mut l = Ledger::default();
        l.apply(&s("b", "a", &["read"]));
        l.apply(&s("c", "b", &[]));
        assert!(l.refusal("c", "send").is_some(), "a grandchild escaped its parent's limit");
        assert!(l.refusal("c", "read").is_none());
        assert!(l.refusal("a", "send").is_none(), "the top run has no limit");
    }

    #[test]
    fn below_lists_each_child_after_its_parent_in_start_order() {
        let mut l = Ledger::default();
        l.apply(&s("z", "turn", &[]));
        l.apply(&s("a", "turn", &[]));
        l.apply(&s("m", "z", &[]));
        let order: Vec<(usize, String)> = l.below("turn").into_iter().map(|(d, s)| (d, s.child)).collect();
        assert_eq!(order, [(1, "z".to_string()), (2, "m".to_string()), (1, "a".to_string())]);
        assert_eq!(l.active_below_count("turn", |r| r == "z" || r == "a"), 2);
        assert_eq!(l.top("m").as_deref(), Some("turn"), "a grandchild lost its chat turn");
        assert_eq!(l.top("turn"), None, "the top run counted as a sub-agent");
    }

    #[test]
    fn by_parent_index_counts_active_and_cleans_on_forget() {
        let mut l = Ledger::default();
        l.apply(&s("c1", "top", &[]));
        l.apply(&s("c2", "top", &[]));
        l.apply(&s("g1", "c1", &[]));
        assert_eq!(l.active_below_count("top", |r| r != "c2"), 2);
        let erased = crate::forget::Erased { person: "alice".into(), runs: ["top".into(), "c1".into()].into_iter().collect(), ..Default::default() };
        crate::forget::Forget::forget(&mut l, &erased);
        assert!(l.below("top").is_empty());
        assert!(l.by_parent.is_empty());
    }

    fn ev(s: &mut State, seq: i64, actor: &str, e: Value) {
        s.apply(&crate::log::Event { seq, at: chrono::Utc::now(), actor: actor.into(), ev: serde_json::from_value(e).unwrap() });
    }

    fn created(s: &mut State, seq: i64, actor: &str, task: &str, run: &str, more: Value) {
        let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 9, "max_actions": 9, "max_usd": 4.0 }, "verifier": false, "instructions": "", "harness": "" });
        let mut e = json!({ "kind": "task_created", "task": task, "run": run, "person": "alice", "text": "x", "config": config });
        for (k, v) in more.as_object().cloned().unwrap_or_default() {
            e[k] = v;
        }
        ev(s, seq, actor, e);
    }

    /// A scheduled run under a grant, in a project, with a sub-agent and
    /// that one's own: the sub-agents were started with no grant, project or
    /// schedule of their own.
    fn scheduled_run_with_sub_agents() -> State {
        let mut s = State::default();
        ev(&mut s, 1, "person:alice", json!({ "kind": "grant_set", "id": "g1", "person": "alice", "apps": ["notes"], "period": "week", "max_usd": 5.0, "cedar": "" }));
        ev(
            &mut s,
            2,
            "person:alice",
            json!({ "kind": "schedule_set", "id": "sc1", "person": "alice", "daily_at": "08:00", "scope": "Works on the notes; sends nothing.", "thread": "th" }),
        );
        let project = json!({ "id": "p1", "name": "Launch", "files": ["f1"] });
        created(&mut s, 3, "schedule:sc1", "top", "rt", json!({ "grant": "g1", "project": project, "scope": "Works on the notes; sends nothing." }));
        ev(&mut s, 4, "kernel", json!({ "kind": "schedule_fired", "id": "sc1", "task": "top" }));
        ev(&mut s, 5, "kernel", json!({ "kind": "sub_agent", "child": "r1", "parent": "rt", "tools": [] }));
        created(&mut s, 6, "run:rt", "c1", "r1", json!({}));
        ev(&mut s, 7, "kernel", json!({ "kind": "sub_agent", "child": "r2", "parent": "r1", "tools": ["notes__list"] }));
        created(&mut s, 8, "run:r1", "c2", "r2", json!({}));
        s
    }

    /// Every part of the parent's authority reaches the sub-agent below it,
    /// found through its parents: the grant, the schedule whose confirmed
    /// scope it keeps to, the project, the requester and the tasks whose
    /// approvals hold for it.
    #[test]
    fn a_sub_agent_carries_its_parents_authority() {
        let s = scheduled_run_with_sub_agents();
        assert_eq!(s.tasks["c2"].grant, None, "the sub-agent was given a grant of its own");
        let t = s.with_authority("r2").expect("no task");
        assert_eq!(t.task_id, "c2", "the sub-agent's own task, with its own goal");
        assert_eq!(t.grant.as_deref(), Some("g1"), "the sub-agent lost its parent's grant");
        assert_eq!(t.schedule.as_deref(), Some("sc1"), "the sub-agent lost the schedule its scope was confirmed for");
        assert_eq!(t.project.as_ref().map(|p| p.id.as_str()), Some("p1"), "the sub-agent left its parent's project");
        assert_eq!(s.authority("r2").map(|t| t.task_id.as_str()), Some("top"));
        assert_eq!(s.requester_run(&s.runs["r2"]).id, "rt", "the sub-agent acts on its parent's words, not the person's");
        assert_eq!(s.lineage("r2"), ["c2", "c1", "top"], "an approval given to a parent's task does not hold for its sub-agent");
        // A run that is no sub-agent stands on its own.
        assert_eq!(s.lineage("rt"), ["top"]);
        assert_eq!(s.requester_run(&s.runs["rt"]).id, "rt");
    }

    /// A sub-agent whose top run is gone has no one's words to act on.
    #[test]
    fn a_sub_agent_whose_parent_is_gone_has_no_requester() {
        let mut s = State::default();
        ev(&mut s, 1, "kernel", json!({ "kind": "sub_agent", "child": "r1", "parent": "gone", "tools": [] }));
        created(&mut s, 2, "run:gone", "c1", "r1", json!({}));
        assert_eq!(s.requester_run(&s.runs["r1"]).task, "", "a sub-agent's goal was read as its person's words");
        assert_eq!(s.with_authority("r1").and_then(|t| t.grant), None);
    }

    /// What a sub-agent spends is its parent's: charged to the parent's
    /// grant and counted against every budget above it.
    #[test]
    fn a_sub_agents_spend_counts_against_its_parents_grant_and_budget() {
        let mut s = scheduled_run_with_sub_agents();
        let usage = json!({ "input_tokens": 1, "output_tokens": 1, "cost_usd": 0.75 });
        ev(&mut s, 9, "model", json!({ "kind": "model_reply", "run": "r2", "step": 1, "usage": usage, "served_model": "m", "stop": "end_turn" }));
        assert_eq!(s.arrangements.grants()["g1"].charges.iter().map(|(_, usd)| *usd).sum::<f64>(), 0.75, "the sub-agent's call was not charged to its parent's grant");
        assert_eq!((s.runs["rt"].sub_usd, s.runs["r1"].sub_usd, s.runs["r2"].sub_usd), (0.75, 0.75, 0.0));
        assert_eq!((s.runs["rt"].spent_usd(), s.runs["r2"].spent_usd()), (0.75, 0.75));
        assert_eq!(s.runs["rt"].usd, 0.0, "the parent's own calls now hold its sub-agent's");
    }

    /// The parent narrows a sub-agent by naming some of its own tools, and
    /// can never widen it: no tool it lacks, and none past its own limit.
    #[test]
    fn a_parent_only_narrows_a_sub_agent_by_its_own_tools() {
        let held: Vec<String> = ["notes__list", "notes__save", "sandbox_exec"].iter().map(|t| t.to_string()).collect();
        let v = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(narrowed(v(&["notes__list"]), &held, vec![]), Ok(v(&["notes__list"])));
        assert_eq!(narrowed(vec![], &held, vec![]), Ok(vec![]), "none named is the parent's own");
        assert_eq!(narrowed(vec![], &held, v(&["notes__list"])), Ok(v(&["notes__list"])), "a limited parent's child escaped its limit");
        assert!(narrowed(v(&["crm__update_record"]), &held, vec![]).is_err(), "a sub-agent was given a tool its parent lacks");
        assert!(narrowed(v(&["notes__save"]), &held, v(&["notes__list"])).is_err(), "a sub-agent was given a tool past its parent's limit");
        assert_eq!(narrowed(v(&["task_contract", "notes__list"]), &held, vec![]), Ok(v(&["notes__list"])), "a retired tool stopped a sub-agent");
        assert_eq!(narrowed(v(&["notes__list", "find_tools"]), &held, vec![]), Ok(v(&["notes__list"])), "naming find_tools stopped a sub-agent");
        // And at the boundary, every limit above binds it.
        let s = scheduled_run_with_sub_agents();
        assert!(s.sub_agents.refusal("r2", "notes__save").is_some());
        assert!(s.sub_agents.refusal("r2", "notes__list").is_none());
    }

    /// A call written before the grant input was retired still starts a
    /// sub-agent: the field is read as nothing.
    #[test]
    fn a_retired_grant_input_is_read_as_nothing() {
        let a: Ask = serde_json::from_value(json!({ "goal": "Check the notes.", "grant": "grant_someone_elses", "tools": ["notes__list"] })).unwrap();
        assert_eq!((a.goal.as_str(), a.tools.as_slice(), a.budget_share), ("Check the notes.", &["notes__list".to_string()][..], None));
        let Some(spec) = crate::tools::builtin_specs(false, false, false, false).into_iter().find(|t| t.name == "start_sub_agent") else { panic!("no start_sub_agent") };
        assert!(spec.input_schema["properties"].get("grant").is_none(), "start_sub_agent still takes a grant");
    }

    #[test]
    fn a_share_of_the_budget_never_exceeds_half() {
        use crate::spend::tree::Used;
        let none = Used::default();
        let b = child_budget(&Budget { max_model_calls: 100, max_actions: 40, max_usd: 2.0 }, none, 0.0, Some(0.9));
        assert_eq!((b.max_model_calls, b.max_actions), (50, 20));
        assert!((b.max_usd - 1.0).abs() < f64::EPSILON);
        // Of what is left: the parent's spend so far, its sub-agents' too, is gone.
        let b = child_budget(&Budget { max_model_calls: 100, max_actions: 40, max_usd: 2.0 }, none, 1.5, Some(0.5));
        assert!((b.max_usd - 0.25).abs() < f64::EPSILON, "a sub-agent got more than its parent has left: {}", b.max_usd);
        assert!(child_budget(&Budget { max_model_calls: 1, max_actions: 1, max_usd: 2.0 }, none, 3.0, None).max_usd == 0.0);
    }

    /// A child's actions and model calls are a share of what its parent's
    /// tree has left, not of the parent's whole limit: a second child of a
    /// parent whose first used 20 of 40 actions gets half of the 20 left.
    #[test]
    fn a_childs_actions_and_calls_are_a_share_of_what_is_left() {
        let mut st = State::default();
        created(&mut st, 1, "person:alice", "top", "rt", json!({}));
        st.sub_agents.apply(&s("r1", "rt", &[]));
        created(&mut st, 2, "run:rt", "c1", "r1", json!({}));
        let rt = st.runs.get_mut("rt").expect("rt");
        (rt.config.budget.max_actions, rt.config.budget.max_model_calls) = (40, 10);
        (rt.actions, rt.model_calls) = (1, 1);
        let r1 = st.runs.get_mut("r1").expect("r1");
        (r1.actions, r1.model_calls) = (19, 4);
        let b = child_budget_for(&st, &st.runs["rt"], Some(0.5));
        assert_eq!((b.max_actions, b.max_model_calls), (10, 2), "a child was given a share of its parent's whole limit");
    }

    /// No run starts more sub-agents than the cap, and none nests past the
    /// depth: a tree is bounded both ways.
    #[test]
    fn a_run_starts_no_more_children_than_the_cap() {
        let mut l = Ledger::default();
        for i in 0..MAX_CHILDREN_PER_RUN {
            assert!(l.may_start("top").is_ok(), "the run was refused its sub-agent {i}");
            l.apply(&s(&format!("c{i}"), "top", &[]));
        }
        assert!(l.may_start("top").is_err(), "a run started more sub-agents than the cap");
        assert!(l.may_start("c0").is_ok(), "a child's own children were counted as its parent's");
        l.apply(&s("g1", "c0", &[]));
        l.apply(&s("g2", "g1", &[]));
        assert_eq!(l.may_start("g2"), Err("Sub-agents cannot be nested this deeply.".to_string()));
    }

    /// Where a turn's sub-agents are shown: in its conversation.
    mod in_chat {
        use super::*;
        use crate::log::Event;
        use serde_json::{json, Value};

        fn ev(seq: i64, actor: &str, ev: Value) -> Event {
            Event { seq, at: chrono::Utc::now(), actor: actor.into(), ev: serde_json::from_value(ev).unwrap() }
        }

        fn created(seq: i64, task: &str, run: &str, chat: Value) -> Event {
            let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 1, "max_actions": 1, "max_usd": 1.0 }, "verifier": false, "instructions": "", "harness": "" });
            ev(seq, "person:alice", json!({ "kind": "task_created", "task": task, "run": run, "person": "alice", "text": "x", "config": config, "chat": chat }))
        }

        /// A sub-agent a chat turn starts, and one it starts in turn, work in
        /// that chat and are not listed as tasks. One a task starts stays with
        /// that task.
        #[test]
        fn sub_agents_of_a_chat_turn_show_in_its_conversation() {
            let mut s = State::default();
            s.apply(&created(1, "turn", "rt", json!({ "thread": "th", "turn": true })));
            s.apply(&created(2, "c1", "r1", Value::Null));
            s.apply(&ev(3, "kernel", json!({ "kind": "sub_agent", "child": "r1", "parent": "rt", "tools": [] })));
            s.apply(&created(4, "c2", "r2", Value::Null));
            s.apply(&ev(5, "kernel", json!({ "kind": "sub_agent", "child": "r2", "parent": "r1", "tools": ["web_fetch"] })));
            s.apply(&ev(6, "kernel", json!({ "kind": "completed", "run": "r2", "summary": "Found three flights." })));
            s.apply(&created(7, "job", "rj", Value::Null));
            s.apply(&created(8, "c3", "r3", Value::Null));
            s.apply(&ev(9, "kernel", json!({ "kind": "sub_agent", "child": "r3", "parent": "rj", "tools": [] })));
            assert!(s.in_chat(&s.tasks["c1"]) && s.in_chat(&s.tasks["c2"]), "a chat turn's sub-agent was listed as a task");
            assert!(!s.in_chat(&s.tasks["c3"]) && !s.in_chat(&s.tasks["job"]), "a task's sub-agent left its task");
        }

        /// One request is one task: a task's sub-agents, nested ones too,
        /// are shown inside it and never listed beside it.
        #[test]
        fn a_tasks_sub_agents_are_not_listed_as_tasks() {
            let mut s = State::default();
            s.apply(&created(1, "job", "rj", Value::Null));
            s.apply(&created(2, "c1", "r1", Value::Null));
            s.apply(&ev(3, "kernel", json!({ "kind": "sub_agent", "child": "r1", "parent": "rj", "tools": [] })));
            s.apply(&created(4, "c2", "r2", Value::Null));
            s.apply(&ev(5, "kernel", json!({ "kind": "sub_agent", "child": "r2", "parent": "r1", "tools": [] })));
            s.apply(&created(6, "turn", "rt", json!({ "thread": "th", "turn": true })));
            let listed: Vec<&str> = ["job", "c1", "c2", "turn"].into_iter().filter(|t| s.listed(&s.tasks[*t])).collect();
            assert_eq!(listed, ["job"], "one request was listed as several tasks");
        }

        #[test]
        fn render_deliverable_preserves_tables_stats_and_findings() {
            let view = json!([
                { "type": "text", "title": "Overview", "text": "Revenue rose 18% YoY." },
                { "type": "stat", "label": "ARR", "value": "$4.2M", "delta": "+18%" },
                { "type": "table", "title": "Regional Breakdown", "columns": ["Region", "Sales"], "rows": [["NA", "$2.5M"], ["EU", "$1.7M"]] },
                { "type": "file", "file": "q3-report.pdf", "caption": "Board deck" }
            ]);
            let out = render_deliverable(&view);
            assert!(out.contains("Revenue rose 18% YoY."), "missing text body: {out}");
            assert!(out.contains("**ARR**: $4.2M (+18%)"), "missing stat: {out}");
            assert!(out.contains("| Region | Sales |") && out.contains("| NA | $2.5M |"), "missing table: {out}");
            assert!(out.contains("[Delivered file: q3-report.pdf — Board deck]"), "missing file ref: {out}");
        }

        #[test]
        fn ask_deserializes_background_flag_default_false_and_explicit_true() {
            let sync_ask: Ask = serde_json::from_value(json!({ "goal": "check prices" })).unwrap();
            assert!(!sync_ask.background);
            let async_ask: Ask = serde_json::from_value(json!({ "goal": "run audit", "background": true })).unwrap();
            assert!(async_ask.background);
        }
    }
}
