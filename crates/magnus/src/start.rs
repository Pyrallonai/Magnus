//! Every run starts here (decisions/2026-12-04-a-run-starts-from-its-origin.md).
//!
//! A starter says where the run comes from (`Origin`) and what it chose for
//! it (`Given`). From the origin this module works out what each starter used
//! to assemble by hand: who starts it (the log's actor, which the state and
//! the outcome ledger read back), the conversation it sits in and the taint
//! and transcript of that conversation, its project, ids fixed by a key,
//! its instructions, and a schedule's modules and quarantine. Admission
//! refuses before anything is written. The run, and whatever the starter
//! records with it, are written together, and the run is woken once.

use crate::chat_thread::Entry;
use crate::events::{ChatOrigin, Ev, Opener};
use crate::kernel::{new_id, Kernel, HARNESS_VERSION};
use crate::state::Schedule;
use crate::tools::Label;
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A run to start: for whom, its words, the files sent with them, where it
/// comes from, and what its starter chose.
pub(crate) struct Start {
    pub person: String,
    pub text: String,
    pub attachments: Vec<Value>,
    pub origin: Origin,
    pub given: Given,
}

impl Start {
    /// `text` for `person` from `origin`, with nothing chosen beyond it.
    pub fn new(person: &str, text: impl Into<String>, origin: Origin) -> Start {
        Start { person: person.into(), text: text.into(), attachments: vec![], origin, given: Given::default() }
    }

    /// The same, with what its starter chose.
    pub fn given(mut self, given: Given) -> Start {
        self.given = given;
        self
    }
}

/// Where a run comes from. Each origin decides who starts it in the log, the
/// conversation it sits in, the taint it starts with before anything
/// `Given` adds, and the instructions it runs under.
pub(crate) enum Origin {
    /// Work someone asked for outside any conversation: from the Tasks page
    /// or the API, a form or view in something Magnus made, an undo, an
    /// experiment, an idea accepted in Explore, an outside agent's request
    /// taken up, a Slack mention, an ask in a shared chat. `by` is who asked
    /// (the run's person, unless someone with the role decided for them).
    Request { by: String },
    /// Magnus following up a quiet shared thread on its own.
    FollowUp,
    /// The person's message in their thread (one that exists, or a `new`
    /// one), or someone else's words they handed over: a turn that reads the
    /// thread as it shows now. An existing thread must be one they may write
    /// in (`Kernel::closed`), or the start is refused with why.
    Message { thread: String, new: bool, spoken: bool },
    /// A message sent again: a turn that reads the thread as it will show
    /// once that message and what followed are hidden.
    Again { thread: String, shown: Vec<Entry> },
    /// The outcome of the ended task `task` returned to its thread: one
    /// turn for that task.
    Outcome { task: String, thread: String },
    /// Open work woke in its conversation: one turn for the wake `key`.
    Work { key: String, thread: String },
    /// A task the person made from their thread: from an entry (and the run
    /// that wrote it, if one did) or from a card a turn showed.
    FromThread { thread: String, from_run: Option<String>, conversation: Vec<Value> },
    /// A task the turn `turn` started in its thread (`create_task`).
    Delegated { thread: String, turn: String, conversation: Vec<Value> },
    /// A schedule's run.
    Schedule(Box<Schedule>),
    /// Magnus's own background work, in no conversation: a review, an
    /// opener for a newly connected app, discovery, an Explore scan.
    Background,
    /// The cold start's welcome conversation.
    Welcome { thread: String },
    /// A sub-agent or a research run of the run `parent`.
    Sub { parent: String },
}

/// What a starter chose for its run, beyond what the origin carries.
#[derive(Default)]
pub(crate) struct Given {
    /// Taint it starts with, joined to its conversation's.
    pub label: Option<Label>,
    /// The person's model, or its parent's; the server's default when none.
    pub model: Option<(String, String)>,
    pub reasoning: Option<String>,
    /// A limit below the server's per-task budget (a grant's remainder, a
    /// sub-agent's share, a retry's). The server's when none: never a figure
    /// the model put on a card or a schedule.
    pub budget: Option<crate::config::Budget>,
    /// Fixed ids, so a request sent again finds the run it already started.
    pub ids: Option<(String, String)>,
    pub title: Option<String>,
    pub files: Vec<String>,
    /// The project of a new thread or of a request outside one. A thread
    /// that has a project keeps it.
    pub project: Option<String>,
    /// Removable modules switched on or off for this run alone.
    pub modules: BTreeMap<String, bool>,
    pub scope: Option<String>,
    pub grant: Option<String>,
    pub experiment: Option<crate::events::ExperimentTag>,
}

/// What an origin carries into the run.
struct Placed {
    actor: String,
    chat: Option<ChatOrigin>,
    label: Label,
    project: Option<String>,
    ids: Option<(String, String)>,
    modules: BTreeMap<String, bool>,
    quarantine: Option<Value>,
}

impl Placed {
    fn by(actor: impl Into<String>) -> Placed {
        Placed { actor: actor.into(), chat: None, label: Label::PRINCIPAL, project: None, ids: None, modules: BTreeMap::new(), quarantine: None }
    }
}

/// The ids a key fixes: the same key always names the same run.
pub(crate) fn keyed(key: &str) -> (String, String) {
    (crate::chat::derived("task", key), crate::chat::derived("run", key))
}

/// A run admitted to start, written by no one yet, with what is recorded
/// beside it.
pub(crate) struct Ready {
    pub task: String,
    pub run: String,
    actor: String,
    created: Ev,
    before: Vec<(String, Ev)>,
    after: Vec<(String, Ev)>,
}

impl Ready {
    /// Record `ev` in the same write, ahead of the run: what the run must
    /// find from its first step (a sub-agent's limits, its compartment).
    pub fn before(&mut self, actor: &str, ev: Ev) {
        self.before.push((actor.into(), ev));
    }

    /// Record `ev` in the same write, after the run: what names it.
    pub fn after(&mut self, actor: &str, ev: Ev) {
        self.after.push((actor.into(), ev));
    }

    /// Who starts it in the log: what records beside it are written as.
    pub fn by(&self) -> &str {
        &self.actor
    }

    /// Every event of the start, in order, for a starter whose own write
    /// carries more than the start (an inbox decision, a message sent
    /// again). That starter writes them and wakes `run` itself.
    pub fn events(self) -> Vec<(String, Ev)> {
        let mut evs = self.before;
        evs.push((self.actor, self.created));
        evs.extend(self.after);
        evs
    }
}

impl Kernel {
    /// Admit `s`, write it and what it was given to record, and wake it
    /// once. Its task and run.
    pub(crate) async fn start(self: &Arc<Self>, s: Start) -> Result<(String, String)> {
        let ready = self.admit(s).await?;
        self.go(ready).await
    }

    /// Write `ready` in one write, then wake its run once.
    pub(crate) async fn go(self: &Arc<Self>, ready: Ready) -> Result<(String, String)> {
        let (task, run) = (ready.task.clone(), ready.run.clone());
        let (actors, evs): (Vec<String>, Vec<Ev>) = ready.events().into_iter().unzip();
        self.emit_all(actors.iter().map(String::as_str).zip(evs).collect()).await?;
        self.wake(&run);
        Ok((task, run))
    }

    /// Write `ready` atomically only when `check(state)` passes under the
    /// checked writer lock; wakes `run` only if committed. Prevents duplicate
    /// leases or concurrent reviews when multiple callers drain the same item.
    pub(crate) async fn go_checked(self: &Arc<Self>, ready: Ready, check: impl FnOnce(&crate::state::State) -> bool) -> Result<Option<(String, String)>> {
        let (task, run) = (ready.task.clone(), ready.run.clone());
        let evs = ready.events();
        let out = self.try_emit_all::<(), ()>(move |s| if check(s) { crate::kernel::CheckedPlan::Emit(evs, ()) } else { crate::kernel::CheckedPlan::Conflict(()) }).await?;
        match out {
            crate::commit::WriteOutcome::Committed { .. } => {
                self.wake(&run);
                Ok(Some((task, run)))
            }
            crate::commit::WriteOutcome::Replayed(()) | crate::commit::WriteOutcome::Conflict(()) => Ok(None),
        }
    }

    /// Whether `s` may start, and the run it starts as. Whatever would
    /// refuse it (a switch or a pause, the person's model access, the
    /// month's spend limits) refuses here, before anything is written.
    pub(crate) async fn admit(&self, s: Start) -> Result<Ready> {
        let Start { person, text, attachments, origin, given: g } = s;
        if let Some(e) = self.refuse_new(&person) {
            return Err(e);
        }
        let _ = &origin;
        let placed = self.place(&person, &text, origin).await?;
        let (task, run) = g.ids.or(placed.ids).unwrap_or_else(|| (new_id("task"), new_id("run")));
        let m = &self.cfg.model;
        // The person's model access and the month's spend limits (`spend`).
        let budget = g.budget.unwrap_or_else(|| self.cfg.budget.clone());
        let ((adapter, model), budget) = self.admit_run(&person, g.model, budget).await?;
        let (mut modules, escalate_to) = self.modules_for(&adapter, &model);
        let escalate_to = self.escalation_for(&person, escalate_to).await;
        modules.extend(placed.modules);
        modules.extend(g.modules);
        crate::outcomes::mark(&mut modules, placed.chat.as_ref());
        let config = crate::events::RunConfig {
            adapter,
            model,
            reasoning: g.reasoning,
            max_retries: m.max_retries,
            max_tokens: m.max_tokens,
            budget,
            verifier: modules.get("verifier").copied().unwrap_or(false),
            modules,
            escalate_to,
            lost: self.cfg.modules.lost.clone(),
            verifier_model: self.cfg.verifier.model.clone(),
            instructions: crate::run::instructions_version(),
            harness: HARNESS_VERSION.into(),
            playbook: self.read(|s| s.library.playbook_version()),
            quarantine: placed.quarantine,
        };
        let project = placed.project.or(g.project).and_then(|id| self.project_context(&person, &id));
        let label = g.label.map_or(placed.label, |l| placed.label.join(l));
        let start_label = self.clean_starting_label(&person, config.playbook, Some(label));
        let created = Ev::TaskCreated {
            task: task.clone(),
            run: run.clone(),
            person,
            text,
            attachments,
            config,
            experiment: g.experiment,
            chat: placed.chat,
            label: Some(start_label),
            explicit_label: true,
            title: g.title,
            files: g.files,
            project,
            scope: g.scope,
            grant: g.grant,
        };
        Ok(Ready { task, run, actor: placed.actor, created, before: vec![], after: vec![] })
    }

    /// What `origin` carries into a run of `person`'s whose words are `text`.
    async fn place(&self, person: &str, text: &str, origin: Origin) -> Result<Placed> {
        let own = format!("person:{person}");
        Ok(match origin {
            Origin::Request { by } => Placed::by(format!("person:{by}")),
            Origin::FollowUp => Placed::by("poll"),
            Origin::Message { thread, new, spoken } => {
                if let Some(closed) = (!new).then(|| self.closed(person, &thread)).flatten() {
                    return Err(closed.into());
                }
                self.turn_in(own, person, thread, spoken).await?
            }
            Origin::Again { thread, shown } => {
                // It reads the thread as it will show, and carries the taint
                // of the runs that wrote that (I2).
                let label = self.label_of(&shown);
                let chat = ChatOrigin { thread: thread.clone(), turn: true, from_run: None, conversation: Self::transcript_of(&shown), opener: None, spoken: false };
                Placed { chat: Some(chat), label, project: self.read(|s| s.project_of(&thread)), ..Placed::by(own) }
            }
            Origin::Outcome { task, thread } => {
                let key = format!("outcome:{task}");
                Placed { ids: Some(keyed(&key)), ..self.turn_in(key, person, thread, false).await? }
            }
            Origin::Work { key, thread } => Placed { ids: Some(keyed(&key)), ..self.turn_in(key, person, thread, false).await? },
            Origin::FromThread { thread, from_run, conversation } => self.task_in(own, thread, from_run, conversation),
            Origin::Delegated { thread, turn, conversation } => self.task_in(format!("chat:{turn}"), thread, Some(turn), conversation),
            Origin::Schedule(sc) => {
                // Each run posts in the conversation the schedule was set up
                // in, where its outcome wakes the agent too (outcomes.rs,
                // owner 2026-11-10). One with no conversation never posts to chat.
                let chat = self.read(|s| crate::schedule_thread::of(s, &sc)).map(|thread| ChatOrigin {
                    thread,
                    turn: false,
                    from_run: None,
                    conversation: vec![],
                    opener: None,
                    spoken: false,
                });
                // A confirmed schedule runs on its own: the verifier judges
                // the criteria no code checks, and only what it cannot judge
                // goes to its person (owner, 2026-11-02; invariant 7 holds).
                let modules = [("verifier".to_string(), true), (crate::outcomes::MODULE.to_string(), true)].into();
                Placed {
                    chat,
                    label: sc.label,
                    project: self.read(|s| s.project_of(&sc.id)),
                    modules,
                    // Unattended and reaching someone else: its untrusted
                    // reads are quarantined from its first step.
                    quarantine: self.unattended_quarantine(&crate::quarantine_runtime::Unattended::schedule(&sc, text)),
                    ..Placed::by(format!("schedule:{}", sc.id))
                }
            }
            Origin::Background => Placed::by("review"),
            Origin::Welcome { thread } => {
                let chat = ChatOrigin { thread, turn: true, from_run: None, conversation: vec![], opener: Some(Box::new(Opener::default())), spoken: false };
                Placed { chat: Some(chat), ..Placed::by("kernel") }
            }
            Origin::Sub { parent } => Placed::by(format!("run:{parent}")),
        })
    }

    /// A turn in `thread`: starts with a clean label so earlier turns do not
    /// permanently lock down unrelated browsing or writes.
    async fn turn_in(&self, actor: String, _person: &str, thread: String, spoken: bool) -> Result<Placed> {
        let conversation = self.conversation(_person, &thread).await?;
        let project = self.read(|s| s.project_of(&thread));
        let chat = ChatOrigin { thread, turn: true, from_run: None, conversation, opener: None, spoken };
        Ok(Placed { chat: Some(chat), label: Label::PRINCIPAL, project, ..Placed::by(actor) })
    }

    /// A task in `thread` that posts its result there, with the
    /// conversation that led to it.
    fn task_in(&self, actor: String, thread: String, from_run: Option<String>, conversation: Vec<Value>) -> Placed {
        let project = self.read(|s| s.project_of(&thread));
        let chat = ChatOrigin { thread, turn: false, from_run, conversation, opener: None, spoken: false };
        Placed { chat: Some(chat), project, ..Placed::by(actor) }
    }

    /// The project's instructions and reference files as they stand now,
    /// while it is `person`'s.
    fn project_context(&self, person: &str, id: &str) -> Option<crate::events::ProjectContext> {
        self.read(|s| {
            let p = s.library.projects().get(id).filter(|p| p.person == person)?;
            let mut files: Vec<&crate::state::LibFile> = s.library.files().values().filter(|f| f.person == person && s.project_of(&f.id).as_deref() == Some(id)).collect();
            files.sort_by_key(|f| f.at);
            Some(crate::events::ProjectContext {
                id: p.id.clone(),
                name: p.name.clone(),
                instructions: p.instructions.clone(),
                files: files.into_iter().map(|f| f.id.clone()).collect(),
            })
        })
    }
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod tests;
