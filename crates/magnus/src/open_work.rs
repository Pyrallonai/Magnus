//! Open work (decisions/2026-11-29-open-work-and-approved-plans.md, evolved
//! under Autonomous execution and recovery §3): work Magnus owns across runs,
//! turns, and waits.
//!
//! All mutations — authenticated HTTP routes (`GET/PATCH/DELETE /v1/open-work`),
//! desktop controls, and the model's `work` and `attention` capabilities —
//! converge on `open_work/command.rs`.
//!
//! Historical `Change::Set` (including legacy `Status::HandedBack`) remains
//! decodable for replay; new writes use `Change::CommandApplied` and never
//! expose `Status::HandedBack` or arbitrary model status overrides.

mod attention_tool;
pub(crate) mod branches;
mod command;
mod tool;
mod turn;
mod wake;

use crate::tools::Label;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use branches::{BranchRecord, BranchStatus, ChannelOrigin};
pub use command::router;
pub(crate) use command::WorkBlockerSpec;
pub(crate) use turn::{turn_reply_shows, turn_thread};
pub(crate) use wake::{due_to_wake, is_reply, news, of_reason, reason, same_app};

fn schema_v1() -> u32 {
    1
}

/// Where a piece of continuing work stands.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Active continuing work with at least one runnable branch.
    Active,
    /// All remaining branches depend on registered events or timers.
    Waiting,
    /// Derived only when a concrete outstanding personal decision blocks all remaining branches.
    NeedsYou,
    /// Resolved, cancelled, or taken over by the owner.
    Done,
    /// Historical replay only (retired from writable model states).
    HandedBack,
}

impl Status {
    pub fn open(self) -> bool {
        matches!(self, Status::Active | Status::Waiting | Status::NeedsYou)
    }

    pub fn word(self) -> &'static str {
        match self {
            Status::Active => "active",
            Status::Waiting => "waiting",
            Status::NeedsYou => "needs you",
            Status::Done => "done",
            Status::HandedBack => "handed back",
        }
    }
}

/// What woke an item.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// A new message on the waited-for thread, or from the waited-for sender.
    Replied,
    /// Its time came first.
    Due,
}

impl Why {
    pub fn word(self) -> &'static str {
        match self {
            Why::Replied => "replied",
            Why::Due => "due",
        }
    }
}

/// Concrete personal decision blocking a specific operation on an item.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkBlocker {
    pub request_id: String,
    #[serde(default)]
    pub operation_id: Option<String>,
    pub generation: u64,
    pub kind: String,
    #[serde(default)]
    pub summary: String,
}

/// Stored idempotent command receipt for `(item_id, command_id)`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CommandReceipt {
    pub command_id: String,
    pub digest: String,
    pub revision: u64,
    pub status: Status,
    pub outcome: String,
}

/// Versioned domain operation applied to an `open_work::Item`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkOp {
    Create {
        #[serde(default)]
        goal_ref: Option<String>,
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        thread: Option<String>,
        #[serde(default)]
        label: Label,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lineage_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel_origin: Option<ChannelOrigin>,
    },
    Amend {
        #[serde(default)]
        label: Label,
    },
    LinkEvidence {
        #[serde(default)]
        evidence_refs: Vec<String>,
    },
    Resolve {
        #[serde(default)]
        evidence_refs: Vec<String>,
    },
    Pause,
    Resume,
    Cancel,
    TakeOver,
    Reassign {
        to_person: String,
    },
    SetWaiting {
        #[serde(default)]
        waiting_app: Option<String>,
        #[serde(default)]
        waiting_thread: Option<String>,
        #[serde(default)]
        by: Option<String>,
        #[serde(default)]
        active_waits: u32,
    },
    SetBlocker {
        request_id: String,
        #[serde(default)]
        operation_id: Option<String>,
        generation: u64,
        kind: String,
        blocks_all_branches: bool,
    },
    ClearBlocker {
        request_id: String,
    },
    /// Free-text branch label is stored in top-level erasable `CommandApplied.what`.
    SpawnBranch {
        branch_id: String,
        #[serde(default)]
        task_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        #[serde(default)]
        budget_usd: Option<f64>,
    },
    CompleteBranch {
        branch_id: String,
        #[serde(default)]
        evidence_refs: Vec<String>,
    },
    /// Free-text failure reason is stored in top-level erasable `CommandApplied.reason`.
    FailBranch {
        branch_id: String,
    },
    SetBranchBlocker {
        branch_id: String,
        #[serde(default)]
        request_id: Option<String>,
    },
    SetBranchWaiting {
        branch_id: String,
        waiting: bool,
    },
    AmendConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lineage_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quiet: Option<bool>,
    },
    BindChannel {
        origin: ChannelOrigin,
    },
}

/// Historical `set` event payload (preserved for log replay).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Set {
    pub id: String,
    pub person: String,
    /// The run that said so.
    pub run: String,
    #[serde(default)]
    pub task: Option<String>,
    /// The conversation the work came from, when it came from one.
    #[serde(default)]
    pub thread: Option<String>,
    pub status: Status,
    /// What the work is for, in a few words.
    #[serde(default)]
    pub what: String,
    /// What Magnus does when the time comes with no reply.
    #[serde(default)]
    pub then: String,
    /// The sender waited on: an address.
    #[serde(default)]
    pub waiting_from: String,
    /// The watched app the reply comes in.
    #[serde(default)]
    pub waiting_app: Option<String>,
    /// The app's thread (or conversation) id the reply comes on.
    #[serde(default)]
    pub waiting_thread: Option<String>,
    /// When to come back with no reply (`commitments::parse_by`).
    #[serde(default)]
    pub by: Option<String>,
    /// The taint of the run that said so: its words may come from mail.
    #[serde(default)]
    pub label: Label,
}

/// Checked, idempotent mutation event on an `open_work::Item`.
/// Free-text fields (`what`, `waiting_from`, `note`, `reason`, `blocker_summary`)
/// are top-level so `events_content.rs` splits them into erasable owner content.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CommandApplied {
    #[serde(default = "schema_v1")]
    pub v: u32,
    pub id: String,
    pub person: String,
    #[serde(default)]
    pub run: Option<String>,
    pub command_id: String,
    pub command_digest: String,
    pub expected_revision: u64,
    pub resulting_revision: u64,
    pub operation: WorkOp,
    #[serde(default)]
    pub what: String,
    #[serde(default)]
    pub waiting_from: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub blocker_summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// Historical item record (kept for replay of prior logs).
    Set(Box<Set>),
    /// Versioned checked command mutation (`open_work/command.rs`).
    CommandApplied(Box<CommandApplied>),
    /// A review started for it.
    Woken { id: String, run: String, why: Why },
    /// A turn started for it in the conversation it came from (`turn.rs`).
    TurnStarted { id: String, person: String, run: String, why: Why },
    /// The person dropped it.
    Dropped { id: String, person: String },
}

impl Change {
    pub fn run(&self) -> Option<&str> {
        match self {
            Change::Set(set) => Some(&set.run),
            Change::CommandApplied(cmd) => cmd.run.as_deref(),
            Change::Woken { run, .. } | Change::TurnStarted { run, .. } => Some(run),
            Change::Dropped { .. } => None,
        }
    }
}

/// One continuing work item as it stands.
#[derive(Serialize, Clone, Debug)]
pub struct Item {
    pub id: String,
    pub person: String,
    pub run: String,
    pub task: Option<String>,
    pub thread: Option<String>,
    pub goal_ref: Option<String>,
    pub revision: u64,
    pub status: Status,
    pub paused: bool,
    pub owner_control: Option<String>,
    pub waiting_app: Option<String>,
    pub waiting_thread: Option<String>,
    pub by: Option<String>,
    pub active_waits: u32,
    pub blocker: Option<WorkBlocker>,
    pub blocks_all_branches: bool,
    pub evidence_refs: Vec<String>,
    /// Independent execution branches under this continuing work objective.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<BranchRecord>,
    /// Originating chat channel bound to this work item for cross-channel continuity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_origin: Option<ChannelOrigin>,
    /// Optional objective-level USD spend ceiling across all branches and woken runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lineage_usd: Option<f64>,
    /// Every mutation's taint, joined.
    pub label: Label,
    /// Events whose content holds its words (recalled through the person's wall).
    pub seqs: Vec<i64>,
    pub at: DateTime<Utc>,
    pub changed: DateTime<Utc>,
    /// What woke it since it was last set, if anything did.
    pub woken: Vec<Why>,
    /// Every run woken for it.
    pub woken_runs: Vec<String>,
}

impl Item {
    /// Whether `run` is working on it: the run that created/updated it, one in
    /// its conversation or task, or one woken for it.
    pub fn concerns(&self, run: &str, task: &str, thread: Option<&str>) -> bool {
        self.run == run
            || self.task.as_deref() == Some(task)
            || (thread.is_some() && self.thread.as_deref() == thread)
            || self.woken_runs.iter().any(|r| r == run)
            || self.branches.iter().any(|b| b.run_id.as_deref() == Some(run))
    }

    /// Derive projected status from concrete operational facts (including concurrent branches).
    pub(crate) fn recompute_open_status(&mut self) {
        branches::recompute_status_with_branches(self);
    }
}

/// A turn started in an item's conversation: the item, its person, when,
/// and where the turn left the item, once it updated it.
#[derive(Clone, Debug)]
pub struct Turn {
    pub item: String,
    pub person: String,
    pub at: DateTime<Utc>,
    pub left: Option<Status>,
}

/// Every person's items, open or closed, plus idempotent command receipts.
#[derive(Default, Clone, Debug)]
pub struct Ledger {
    items: BTreeMap<String, Item>,
    /// Turns by their run.
    turns: BTreeMap<String, Turn>,
    /// Idempotent command receipts keyed by `(item_id, command_id)`.
    receipts: BTreeMap<(String, String), (String, CommandReceipt)>,
}

/// Their items, which say what they are working on.
impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.items.retain(|_, i| !who.is(&i.person));
        self.turns.retain(|_, t| !who.is(&t.person));
        self.receipts.retain(|_, (owner, _)| !who.is(owner));
    }
}

impl Ledger {
    pub fn apply(&mut self, seq: i64, at: DateTime<Utc>, c: &Change) {
        match c {
            Change::Set(set) => {
                let Set { id, person, run, task, thread, status, waiting_app, waiting_thread, by, label, .. } = &**set;
                if let Some(t) = self.turns.get_mut(run).filter(|t| &t.item == id && &t.person == person) {
                    t.left = Some(*status);
                }
                let i = self.items.entry(id.clone()).or_insert_with(|| Item {
                    id: id.clone(),
                    person: person.clone(),
                    run: run.clone(),
                    task: task.clone(),
                    thread: thread.clone(),
                    goal_ref: task.clone().or_else(|| thread.clone()),
                    revision: 0,
                    status: *status,
                    paused: false,
                    owner_control: None,
                    waiting_app: None,
                    waiting_thread: None,
                    by: None,
                    active_waits: 0,
                    blocker: None,
                    blocks_all_branches: false,
                    evidence_refs: vec![],
                    branches: vec![],
                    channel_origin: None,
                    max_lineage_usd: None,
                    label: Label::default(),
                    seqs: vec![],
                    at,
                    changed: at,
                    woken: vec![],
                    woken_runs: vec![],
                });
                if &i.person != person {
                    return;
                }
                i.revision = i.revision.saturating_add(1);
                i.run = run.clone();
                i.task = i.task.take().or_else(|| task.clone());
                i.thread = i.thread.take().or_else(|| thread.clone());
                i.status = *status;
                i.waiting_app = waiting_app.clone();
                i.waiting_thread = waiting_thread.clone();
                i.by = by.clone();
                i.active_waits = if *status == Status::Waiting { 1 } else { 0 };
                i.label = i.label.join(*label);
                i.seqs.push(seq);
                i.changed = at;
                i.woken.clear();
            }
            Change::CommandApplied(cmd) => {
                self.apply_command(seq, at, cmd);
            }
            Change::Woken { id, run, why } => {
                if let Some(i) = self.items.get_mut(id) {
                    i.woken.push(*why);
                    i.woken_runs.push(run.clone());
                }
            }
            Change::TurnStarted { id, person, run, why } => {
                let Some(i) = self.items.get_mut(id).filter(|i| &i.person == person) else { return };
                i.woken.push(*why);
                i.woken_runs.push(run.clone());
                self.turns.insert(run.clone(), Turn { item: id.clone(), person: person.clone(), at, left: None });
            }
            Change::Dropped { id, person } => {
                if self.items.get(id).is_some_and(|i| &i.person == person) {
                    self.items.remove(id);
                }
            }
        }
    }

    fn apply_command(&mut self, seq: i64, at: DateTime<Utc>, cmd: &CommandApplied) {
        match &cmd.operation {
            WorkOp::Create { goal_ref, task, thread, label, max_lineage_usd, channel_origin } => {
                if self.items.contains_key(&cmd.id) {
                    return;
                }
                let item = Item {
                    id: cmd.id.clone(),
                    person: cmd.person.clone(),
                    run: cmd.run.clone().unwrap_or_default(),
                    task: task.clone(),
                    thread: thread.clone(),
                    goal_ref: goal_ref.clone().or_else(|| task.clone()).or_else(|| thread.clone()),
                    revision: cmd.resulting_revision.max(1),
                    status: Status::Active,
                    paused: false,
                    owner_control: None,
                    waiting_app: None,
                    waiting_thread: None,
                    by: None,
                    active_waits: 0,
                    blocker: None,
                    blocks_all_branches: false,
                    evidence_refs: vec![],
                    branches: vec![],
                    channel_origin: channel_origin.clone(),
                    max_lineage_usd: *max_lineage_usd,
                    label: *label,
                    seqs: vec![seq],
                    at,
                    changed: at,
                    woken: vec![],
                    woken_runs: cmd.run.iter().filter(|r| !r.is_empty()).cloned().collect(),
                };
                self.items.insert(cmd.id.clone(), item);
            }
            op => {
                let Some(i) = self.items.get_mut(&cmd.id) else { return };
                if i.person != cmd.person {
                    return;
                }
                i.revision = cmd.resulting_revision.max(i.revision.saturating_add(1));
                if let Some(run) = cmd.run.as_ref().filter(|r| !r.is_empty()) {
                    if !i.woken_runs.iter().any(|r| r == run) {
                        i.woken_runs.push(run.clone());
                    }
                    if !matches!(op, WorkOp::CompleteBranch { .. } | WorkOp::FailBranch { .. } | WorkOp::SetBranchBlocker { .. } | WorkOp::SetBranchWaiting { .. }) {
                        i.run = run.clone();
                    }
                }
                match op {
                    WorkOp::Create { .. } => {}
                    WorkOp::Amend { label } => {
                        i.label = i.label.join(*label);
                        i.seqs.push(seq);
                    }
                    WorkOp::LinkEvidence { evidence_refs } => {
                        for r in evidence_refs {
                            if !i.evidence_refs.contains(r) {
                                i.evidence_refs.push(r.clone());
                            }
                        }
                    }
                    WorkOp::Resolve { evidence_refs } => {
                        for r in evidence_refs {
                            if !i.evidence_refs.contains(r) {
                                i.evidence_refs.push(r.clone());
                            }
                        }
                        i.status = Status::Done;
                        i.blocker = None;
                        i.blocks_all_branches = false;
                        i.active_waits = 0;
                        i.waiting_app = None;
                        i.waiting_thread = None;
                        i.by = None;
                    }
                    WorkOp::Pause => {
                        i.paused = true;
                    }
                    WorkOp::Resume => {
                        i.paused = false;
                    }
                    WorkOp::Cancel => {
                        i.status = Status::Done;
                        i.paused = false;
                        i.owner_control = Some("cancelled".into());
                        i.blocker = None;
                        i.blocks_all_branches = false;
                        i.active_waits = 0;
                        i.waiting_app = None;
                        i.waiting_thread = None;
                        i.by = None;
                    }
                    WorkOp::TakeOver => {
                        i.status = Status::Done;
                        i.paused = false;
                        i.owner_control = Some("taken_over".into());
                        i.blocker = None;
                        i.blocks_all_branches = false;
                        i.active_waits = 0;
                        i.waiting_app = None;
                        i.waiting_thread = None;
                        i.by = None;
                    }
                    WorkOp::Reassign { to_person } => {
                        // Never carry private thread/wait/credential/content bindings across owners.
                        i.person = to_person.clone();
                        i.thread = None;
                        i.waiting_app = None;
                        i.waiting_thread = None;
                        i.by = None;
                        i.active_waits = 0;
                        i.blocker = None;
                        i.blocks_all_branches = false;
                        i.woken.clear();
                        i.woken_runs.clear();
                        for b in &mut i.branches {
                            b.label = b.branch_id.clone();
                            b.failure_reason = None;
                            b.label_seq = None;
                            b.failure_seq = None;
                        }
                        i.seqs = vec![seq];
                        i.recompute_open_status();
                    }
                    WorkOp::SetWaiting { waiting_app, waiting_thread, by, active_waits } => {
                        i.waiting_app = waiting_app.clone();
                        i.waiting_thread = waiting_thread.clone();
                        i.by = by.clone();
                        i.active_waits = *active_waits;
                        i.seqs.push(seq);
                        i.woken.clear();
                        i.recompute_open_status();
                    }
                    WorkOp::SetBlocker { request_id, operation_id, generation, kind, blocks_all_branches } => {
                        // `blocker_summary` is stripped into owner-scoped `public.content` and
                        // recalled via `i.seqs` so it survives restart and erasure cleanly.
                        i.blocker = Some(WorkBlocker {
                            request_id: request_id.clone(),
                            operation_id: operation_id.clone(),
                            generation: *generation,
                            kind: kind.clone(),
                            summary: String::new(),
                        });
                        i.seqs.push(seq);
                        i.blocks_all_branches = *blocks_all_branches;
                        i.recompute_open_status();
                    }
                    WorkOp::ClearBlocker { request_id } => {
                        if i.blocker.as_ref().is_some_and(|b| b.request_id == *request_id) {
                            i.blocker = None;
                            i.blocks_all_branches = false;
                            i.recompute_open_status();
                        }
                    }
                    other => {
                        let _ = branches::apply_branch_op(i, seq, other, &cmd.what, &cmd.reason);
                    }
                }
                i.changed = at;
                if let Some(run) = &cmd.run {
                    if let Some(t) = self.turns.get_mut(run).filter(|t| t.item == cmd.id && t.person == i.person) {
                        t.left = Some(i.status);
                    }
                }
            }
        }
        if let Some(item) = self.items.get(&cmd.id) {
            let receipt =
                CommandReceipt { command_id: cmd.command_id.clone(), digest: cmd.command_digest.clone(), revision: item.revision, status: item.status, outcome: "applied".into() };
            self.receipts.insert((cmd.id.clone(), cmd.command_id.clone()), (cmd.person.clone(), receipt));
        }
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.items.get(id)
    }

    pub fn receipt(&self, person: &str, id: &str, command_id: &str) -> Option<&CommandReceipt> {
        self.receipts.get(&(id.to_string(), command_id.to_string())).filter(|(owner, _)| owner == person).map(|(_, r)| r)
    }

    /// The person's open items, oldest first.
    pub fn open_of<'a>(&'a self, person: &'a str) -> impl Iterator<Item = &'a Item> + 'a {
        let mut v: Vec<&Item> = self.items.values().filter(|i| i.person == person && i.status.open()).collect();
        v.sort_by_key(|i| i.at);
        v.into_iter()
    }

    /// The turn `run` is, when it is one started for an item.
    pub fn turn(&self, run: &str) -> Option<&Turn> {
        self.turns.get(run)
    }

    /// When the person's turns for items started, which their wake budget counts.
    pub fn turn_starts<'a>(&'a self, person: &'a str) -> impl Iterator<Item = &'a DateTime<Utc>> + 'a {
        self.turns.values().filter(move |t| t.person == person).map(|t| &t.at)
    }

    /// The person's items, open and closed.
    pub fn of<'a>(&'a self, person: &'a str) -> impl Iterator<Item = &'a Item> + 'a {
        self.items.values().filter(move |i| i.person == person)
    }

    /// Every item across all people (for aggregate privacy-preserving telemetry).
    pub fn all(&self) -> impl Iterator<Item = &Item> {
        self.items.values()
    }
}

/// Read an item's status word from a JSON value when rendering historical payloads.
pub(crate) fn status_str(status: Status) -> &'static str {
    match status {
        Status::Active => "active",
        Status::Waiting => "waiting",
        Status::NeedsYou => "needs_you",
        Status::Done => "done",
        Status::HandedBack => "handed_back",
    }
}

/// Optional JSON helper for tests and routes.
pub(crate) fn receipt_json(id: &str, r: &CommandReceipt) -> Value {
    serde_json::json!({
        "id": id,
        "command_id": r.command_id,
        "revision": r.revision,
        "status": status_str(r.status),
        "outcome": r.outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(id: &str, person: &str, run: &str, status: Status) -> Change {
        Change::Set(Box::new(Set {
            id: id.into(),
            person: person.into(),
            run: run.into(),
            task: Some(format!("t-{run}")),
            thread: Some("th1".into()),
            status,
            what: "follow up".into(),
            then: String::new(),
            waiting_from: String::new(),
            waiting_app: Some("gmail".into()),
            waiting_thread: Some("abc".into()),
            by: Some("2026-12-04".into()),
            label: Label { untrusted: true, private: true },
        }))
    }

    #[test]
    fn an_item_stays_open_until_it_is_done_and_a_set_rearms_its_wakes() {
        let mut l = Ledger::default();
        l.apply(1, Utc::now(), &set("work_1", "sam", "r1", Status::Waiting));
        assert_eq!(l.open_of("sam").count(), 1);
        l.apply(2, Utc::now(), &Change::Woken { id: "work_1".into(), run: "r2".into(), why: Why::Replied });
        let i = l.get("work_1").unwrap();
        assert_eq!(i.woken, vec![Why::Replied]);
        assert!(i.concerns("r2", "t-other", None), "the run woken for it works on it");
        l.apply(3, Utc::now(), &set("work_1", "sam", "r2", Status::Waiting));
        assert!(l.get("work_1").unwrap().woken.is_empty(), "a new set waits afresh");
        assert_eq!(l.get("work_1").unwrap().seqs, vec![1, 3]);
        l.apply(4, Utc::now(), &set("work_1", "sam", "r2", Status::Done));
        assert_eq!(l.open_of("sam").count(), 0);
        assert_eq!(l.of("sam").count(), 1);
    }

    #[test]
    fn a_turn_for_an_item_keeps_where_it_left_it() {
        let mut l = Ledger::default();
        l.apply(1, Utc::now(), &set("work_1", "sam", "r1", Status::Waiting));
        l.apply(2, Utc::now(), &Change::TurnStarted { id: "work_1".into(), person: "bob".into(), run: "r_bob".into(), why: Why::Replied });
        assert!(l.turn("r_bob").is_none(), "someone else's turn for sam's item");
        l.apply(3, Utc::now(), &Change::TurnStarted { id: "work_1".into(), person: "sam".into(), run: "r2".into(), why: Why::Replied });
        assert_eq!(l.get("work_1").unwrap().woken_runs, vec!["r2".to_string()]);
        assert_eq!(l.turn("r2").map(|t| (t.item.as_str(), t.left)), Some(("work_1", None)));
        l.apply(4, Utc::now(), &set("work_1", "sam", "r2", Status::Done));
        assert_eq!(l.turn("r2").and_then(|t| t.left), Some(Status::Done));
        assert_eq!(l.turn_starts("sam").count(), 1);
        assert_eq!(l.turn_starts("bob").count(), 0);
        l.apply(5, Utc::now(), &Change::Dropped { id: "work_1".into(), person: "sam".into() });
        assert!(l.turn("r2").is_some());
    }

    #[test]
    fn only_its_person_changes_or_drops_an_item() {
        let mut l = Ledger::default();
        l.apply(1, Utc::now(), &set("work_1", "sam", "r1", Status::Waiting));
        l.apply(2, Utc::now(), &set("work_1", "bob", "r9", Status::Done));
        assert_eq!(l.get("work_1").unwrap().status, Status::Waiting);
        l.apply(3, Utc::now(), &Change::Dropped { id: "work_1".into(), person: "bob".into() });
        assert!(l.get("work_1").is_some());
        l.apply(4, Utc::now(), &Change::Dropped { id: "work_1".into(), person: "sam".into() });
        assert!(l.get("work_1").is_none());
        assert_eq!(l.open_of("bob").count(), 0);
    }
}
