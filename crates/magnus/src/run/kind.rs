//! What kind of run this is, named once (2026-11-13-run-kind). Every
//! question the kernel asks about a run's kind (which prompt it runs
//! under, whether it ends with its answer, whether it is background work,
//! where its outcome goes) is answered here from one reading of the log,
//! instead of being re-derived from the task's flags at each call site.
//!
//! A sub-agent's kind holds the kind of the run at the top of its parents,
//! looked up through the chain as its authority is (2026-11-10, sub-agents
//! carry their parent's authority): it is background work or scheduled
//! work exactly when its top run is. Its own prompt and tools are
//! a task's: it is no chat turn, and does not talk in a thread.

use crate::state::State;

/// The kind of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunKind {
    /// The person's message, answered in its thread (an opener too).
    ChatTurn,
    /// A chat turn the server started to return an ended task's outcome
    /// (`outcomes`): the person asked nothing in it.
    OutcomeTurn,
    /// A chat turn the server started in the conversation open work came
    /// from, once a reply or its time woke it (`open_work`): the person
    /// asked nothing in it, and it is Magnus's own initiative, as a review
    /// is.
    WorkTurn,
    /// A task delegated from an autonomous/unattended turn (e.g. a woken work
    /// turn): inherits unattended classification and loop policy.
    AutonomousTask,
    /// Work the person asked for, from a conversation or elsewhere.
    Task,
    /// A schedule's run.
    Scheduled,
    /// A proactive review: Magnus's own wake.
    Review,
    /// A watch poll: a quiet read.
    Poll,
    /// A sub-agent, with the kind of the run at the top of its parents.
    SubAgent(Box<RunKind>),
}

/// Which instructions a run's system context starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    Review,
    Chat,
    Task,
}

impl Prompt {
    pub fn text(self) -> &'static str {
        match self {
            Prompt::Review => super::REVIEW_INSTRUCTIONS,
            Prompt::Chat => super::CHAT_INSTRUCTIONS,
            Prompt::Task => super::INSTRUCTIONS,
        }
    }
}

/// Where an ended run's outcome goes back to the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeReturn {
    /// A sub-agent's: to its parent, as its tool's result.
    ToParent,
    /// A task from a conversation: a turn in that conversation.
    ToConversation,
    /// A scheduled run's: a turn in the schedule's own thread.
    ToScheduleThread,
}

impl OutcomeReturn {
    /// Whether the agent's handling of it stands in for the failure notice
    /// in the person's inbox (K24 holds through the thread). A scheduled
    /// run keeps its notice: nobody is in its thread when it fails.
    pub fn replaces_notice(self) -> bool {
        self != OutcomeReturn::ToScheduleThread
    }
}

impl RunKind {
    /// The kind of `run`, through its parent chain. A run the log does not
    /// hold reads as a plain task, which answers no to every question.
    pub fn of(s: &State, run: &str) -> RunKind {
        match s.sub_agents.top(run) {
            Some(top) => RunKind::SubAgent(Box::new(Self::own(s, &top))),
            None => Self::own(s, run),
        }
    }

    fn own(s: &State, run: &str) -> RunKind {
        let Some(t) = s.runs.get(run).and_then(|r| s.tasks.get(&r.task)) else { return RunKind::Task };
        if t.is_chat_turn() {
            return if s.outcomes.of(&t.task_id).is_some() {
                RunKind::OutcomeTurn
            } else if s.open_work.turn(run).is_some() {
                RunKind::WorkTurn
            } else {
                RunKind::ChatTurn
            };
        }
        if t.review {
            RunKind::Review
        } else if t.poll {
            RunKind::Poll
        } else if t.schedule.is_some() {
            RunKind::Scheduled
        } else if t.chat.as_ref().and_then(|c| c.from_run.as_deref()).filter(|parent| *parent != run).is_some_and(|parent| Self::of(s, parent).unattended()) {
            RunKind::AutonomousTask
        } else {
            RunKind::Task
        }
    }

    /// A chat turn of the person's (an outcome or work turn too): offered
    /// the chat tools and `show`, never a task's records, and told the
    /// person's grants.
    pub fn is_chat_turn(&self) -> bool {
        matches!(self, RunKind::ChatTurn | RunKind::OutcomeTurn | RunKind::WorkTurn)
    }

    /// A turn the server started, whose text is not the person's: an
    /// outcome turn or a work turn. It reports, and asked nothing itself.
    pub fn server_turn(&self) -> bool {
        matches!(self, RunKind::OutcomeTurn | RunKind::WorkTurn)
    }

    /// The instructions it runs under. A sub-agent's are a task's.
    pub fn prompt(&self) -> Prompt {
        match self {
            RunKind::Review => Prompt::Review,
            _ if self.is_chat_turn() => Prompt::Chat,
            _ => Prompt::Task,
        }
    }

    /// Magnus's own background work (`Task::background`), a sub-agent of
    /// it included: it reaches the person only through what it produces.
    pub fn is_background(&self) -> bool {
        match self {
            RunKind::Review | RunKind::Poll => true,
            RunKind::SubAgent(top) => top.is_background(),
            _ => false,
        }
    }

    /// A schedule's run, or a sub-agent of one: it sets up no schedule.
    pub fn under_schedule(&self) -> bool {
        match self {
            RunKind::Scheduled => true,
            RunKind::SubAgent(top) => top.under_schedule(),
            _ => false,
        }
    }

    /// Work nobody watches as it runs, whose asks expire (`unattended`): a
    /// work turn and any child task it delegates inherit this.
    pub fn unattended(&self) -> bool {
        match self {
            RunKind::WorkTurn | RunKind::AutonomousTask => true,
            RunKind::SubAgent(top) => top.unattended(),
            _ => self.under_schedule() || self.is_background(),
        }
    }

    /// Whether the loop policy (`suggest`, `interrupt`, `act`) governs it
    /// (#368): a review, schedule, work turn, or autonomous child task.
    pub fn loop_governed(&self) -> bool {
        match self {
            RunKind::Review | RunKind::Scheduled | RunKind::WorkTurn | RunKind::AutonomousTask => true,
            RunKind::SubAgent(top) => top.loop_governed(),
            _ => false,
        }
    }

    /// Whether its end wakes a review: not background work, not a chat
    /// turn, whose person is already there (#237), and not a sub-agent,
    /// whose end goes to its parent. An end whose outcome returns as a
    /// turn wakes none either (`State::end_wakes_review`).
    pub fn end_wakes_review(&self) -> bool {
        !self.is_background() && !self.is_chat_turn() && !matches!(self, RunKind::SubAgent(_))
    }

    /// What kind of work it is in the agents list, without its words.
    pub fn label(&self) -> &'static str {
        match self {
            RunKind::SubAgent(_) => "sub_agent",
            _ if self.is_background() => "background",
            RunKind::Scheduled => "scheduled",
            _ if self.is_chat_turn() => "chat",
            _ => "task",
        }
    }
}

impl State {
    /// The kind of `run` (`RunKind::of`).
    pub fn run_kind(&self, run: &str) -> RunKind {
        RunKind::of(self, run)
    }

    /// Where this run's end comes back to the agent, if it does: a
    /// sub-agent's to its parent; a task from a conversation still there,
    /// or a scheduled run, to its thread, when it carries the
    /// `returns_outcome` module (2026-11-09, outcomes return to the agent).
    pub fn outcome_return(&self, run: &str) -> Option<OutcomeReturn> {
        let kind = self.run_kind(run);
        if matches!(kind, RunKind::SubAgent(_)) {
            return Some(OutcomeReturn::ToParent);
        }
        let r = self.runs.get(run).filter(|r| r.config.module(crate::outcomes::MODULE))?;
        let thread = self.tasks.get(&r.task).and_then(|t| t.chat.as_ref()).filter(|c| !c.turn).map(|c| c.thread.as_str())?;
        if self.trash.gone(thread) {
            return None;
        }
        Some(if kind == RunKind::Scheduled { OutcomeReturn::ToScheduleThread } else { OutcomeReturn::ToConversation })
    }

    /// Whether this ended run's outcome comes back to the agent as a turn in
    /// its conversation, or to its parent as a sub-agent's result. Such an
    /// end wakes no review as well: the agent already has it, and one end
    /// makes one run.
    pub fn outcome_turn_follows(&self, run: &str) -> bool {
        self.outcome_return(run).is_some()
    }

    /// Whether the loop may `op` (`suggest`, `interrupt`, `act`) for this
    /// run, by `person`'s policy: a run the loop policy does not govern
    /// (`RunKind::loop_governed`) is allowed; a governed one needs the
    /// policy's leave (#368). A sub-agent is governed as its top run is,
    /// with its own taint. Some reason denies, following the boundary's
    /// fail-closed rule: a run, or a top run, whose task the log does not
    /// hold, or no person.
    pub fn loop_deny(&self, run: &crate::state::Run, person: Option<&crate::config::Person>, op: &str, tool: Option<&crate::policy::ToolFacts>) -> Option<String> {
        let held = |r: &str| self.runs.get(r).is_some_and(|r| self.tasks.contains_key(&r.task));
        if !self.tasks.contains_key(&run.task) || self.sub_agents.top(&run.id).is_some_and(|top| !held(&top)) {
            return Some("policy cannot evaluate the loop action: the run has no task".into());
        }
        if !self.run_kind(&run.id).loop_governed() {
            return None;
        }
        let Some(person) = person else { return Some("policy cannot evaluate the loop action: the run has no person".into()) };
        match crate::policy::loop_allowed(self.org.policies(), person, op, tool, run.untrusted, run.private) {
            Ok(_) => None,
            Err(crate::policy::LoopDeny::Forbidden(r)) | Err(crate::policy::LoopDeny::Broken(r)) => Some(r),
        }
    }

    /// Whether this run's end wakes its person's review (`RunKind::end_wakes_review`).
    pub fn end_wakes_review(&self, run: &str) -> bool {
        self.run_kind(run).end_wakes_review() && !self.outcome_turn_follows(run) && !self.quiet_system_end(run)
    }

    /// Whether `run` is a system task (the heartbeat) that finished well.
    /// It already reviewed what it found and stays silent, so its end
    /// wakes no second review (2026-11-25-a-system-task-ends-quietly). A
    /// failed one still wakes one.
    fn quiet_system_end(&self, run: &str) -> bool {
        let Some(r) = self.runs.get(run) else { return false };
        r.status == crate::state::Status::Completed && self.tasks.get(&r.task).is_some_and(|t| crate::outcomes::is_system_task(self, t, r))
    }
}

impl crate::kernel::Kernel {
    /// The kind of `run` as the log stands now.
    pub fn run_kind(&self, run: &str) -> RunKind {
        self.read(|s| RunKind::of(s, run))
    }
}

#[cfg(test)]
#[path = "kind_tests.rs"]
mod tests;
