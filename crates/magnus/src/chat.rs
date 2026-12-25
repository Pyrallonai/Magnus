//! Chat. A person's message is a chat turn: a run without a contract that
//! ends with its answer. The model decides what the message calls for (an
//! answer, a task, a schedule for the person to confirm, or a question);
//! no code classifies it. Whatever a turn does goes through `execute()`.
//! A thread is derived from the log: its turns, the tasks they started with
//! their results, and the schedule cards with what the person decided.

use crate::boundary::Action;
use crate::chat_thread::{Entry, Kind};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::start::{Given, Origin, Start};
use crate::state::{Run, Status, Task};
use crate::tools::Label;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::sync::Arc;

/// An id fixed by the action's idempotency key, so a call resent after a
/// restart finds what the first one made.
pub(crate) fn derived(prefix: &str, key: &str) -> String {
    use sha2::Digest;
    format!("{prefix}_{}", &hex::encode(sha2::Sha256::digest(key.as_bytes()))[..32])
}

/// A schedule's own thread, from before work stopped making threads
/// (owner, 2026-11-16): the runs of one set up outside a conversation
/// posted there. Old logs still have them; nothing new posts to one.
pub fn schedule_thread(schedule: &str) -> String {
    format!("schedule-{schedule}")
}

/// Whether an id names a conversation: one the person started (or a
/// branch), or a schedule's own thread from an old log, which the person
/// may delete like any other.
pub fn is_thread_id(id: &str) -> bool {
    id.starts_with("thread_") || id.starts_with("schedule-")
}

/// Why a card decision was not taken.
pub enum CardRefusal {
    NotFound,
    Decided,
    Invalid(String),
}

/// A message the person writes in their own chat, from the app or a
/// channel.
#[derive(Default, Clone)]
pub struct Message {
    pub text: String,
    /// A thread of theirs, or None to start one.
    pub thread: Option<String>,
    /// The model they chose for it (the server's when none).
    pub model: Option<(String, String)>,
    pub reasoning: Option<String>,
    pub experiment: Option<crate::events::ExperimentTag>,
    /// Files already theirs, by their library ids.
    pub files: Vec<String>,
    /// Files arriving with it: kept in the same write as its turn, all or
    /// none, in the thread it is written in.
    pub uploads: Vec<crate::library::Upload>,
    /// The project of a new thread. A thread keeps its own project, or none.
    pub project: Option<String>,
    /// Said aloud in a voice conversation.
    pub spoken: bool,
    /// Someone else's words the person passed on (a forward, Slack's Send to
    /// Magnus): the turn reads them as evidence, so it starts untrusted.
    pub from_others: bool,
}

/// Why a person may not write in a thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Closed {
    /// Not a thread of theirs, or one they deleted.
    Missing,
    /// They shared it into `workspace`'s `channel`: it carries on there.
    Shared { workspace: String, channel: String },
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Closed::Missing => write!(f, "no such thread"),
            Closed::Shared { .. } => write!(f, "this chat is shared now: carry it on where it was shared"),
        }
    }
}

impl std::error::Error for Closed {}

impl Kernel {
    /// The person writes in a thread of theirs, or starts one, wherever they
    /// write from. The thread and the turn's task, or why they may not write
    /// in that thread.
    pub async fn chat_say(self: &Arc<Self>, person: &str, m: Message) -> Result<std::result::Result<(String, String), Closed>> {
        let (thread, new) = match m.thread {
            Some(t) => (t, false),
            None => (new_id("thread"), true),
        };
        let mut files = m.files;
        let mut uploaded = vec![];
        for u in m.uploads {
            let id = new_id("file");
            uploaded.push(u.event(&id, person, &thread));
            files.push(id);
        }
        let origin = Origin::Message { thread: thread.clone(), new, spoken: m.spoken };
        let label = m.from_others.then_some(Label::UNTRUSTED);
        let project = if new { m.project } else { None };
        let given = Given { model: m.model, reasoning: m.reasoning, experiment: m.experiment, files, project, label, ..Default::default() };
        let mut ready = match self.admit(Start::new(person, m.text.clone(), origin).given(given)).await {
            Ok(r) => r,
            Err(e) => {
                return match e.downcast::<Closed>() {
                    Ok(c) => Ok(Err(c)),
                    Err(e) => Err(e),
                }
            }
        };
        let actor = format!("person:{person}");
        for ev in uploaded {
            ready.before(&actor, ev);
        }
        let (task, _) = self.go(ready).await?;
        // Someone else's words never reach running work as the person's: the
        // work hears only that a message was passed on, and the turn reads it.
        self.tell_working(person, &thread, &task, (!m.from_others).then_some(m.text.as_str())).await;
        Ok(Ok((thread, task)))
    }

    /// Why `person` may not write in `thread` now, if they may not: the one
    /// rule for every place they write from.
    pub fn closed(&self, person: &str, thread: &str) -> Option<Closed> {
        if let Some((workspace, channel)) = self.read(|s| s.shared.shared_chat(person, thread)) {
            return Some(Closed::Shared { workspace, channel });
        }
        let branch = self.read(|s| s.thread_extras.branches().get(thread).is_some_and(|b| b.person == person));
        (self.thread_gone(thread) || (self.thread(person, thread).is_empty() && !branch)).then_some(Closed::Missing)
    }

    /// The tasks working in the thread hear of the person's new message,
    /// the one turn `task` answers: its words when they are the person's
    /// (`said`), and only that it came when it was someone else's passed on.
    pub(crate) async fn tell_working(&self, person: &str, thread: &str, task: &str, said: Option<&str>) {
        let active_runs: Vec<(String, u32)> = self.read(|s| {
            s.tasks
                .values()
                .filter(|t| t.person == person && t.task_id != task && t.chat.as_ref().is_some_and(|c| !c.turn && c.thread == thread))
                .filter_map(|t| s.runs.get(&t.run_id))
                .filter(|r| r.status == Status::Running)
                .map(|r| (r.id.clone(), r.replies.len() as u32))
                .collect()
        });
        for (run_id, step) in active_runs {
            let note = match said {
                Some(text) => format!("The person sent a new message in this conversation while you are working: {text}"),
                None => "The person passed on a message from someone else in this conversation while you are working. Its words are not shown here: a new turn reads them as other people's words.".to_string(),
            };
            let _ = self.emit(&format!("person:{person}"), Ev::Notice { run: run_id, step, text: note }).await;
        }
    }

    /// The person's threads, most recent first, each titled by its first
    /// message, recalled for them.
    pub async fn threads(&self, person: &str) -> anyhow::Result<Vec<Value>> {
        let w = self.person_words(person).await?;
        Ok(self.threads_with(person, &w))
    }

    /// Whether the person has this thread (no words are recalled).
    pub fn has_thread(&self, person: &str, thread: &str) -> bool {
        self.threads_with(person, &Default::default()).iter().any(|t| t["thread"] == thread)
    }

    fn threads_with(&self, person: &str, w: &crate::recall::Words) -> Vec<Value> {
        let mut by: std::collections::BTreeMap<String, (DateTime<Utc>, DateTime<Utc>, String)> = Default::default();
        // The conversations Magnus opened, with the turn that opened them.
        let mut opened: std::collections::HashMap<String, (crate::events::Opener, String)> = Default::default();
        self.read(|s| {
            for t in s.tasks.values().filter(|t| t.person == person) {
                let Some(c) = t.chat.as_ref() else { continue };
                // An opener is titled by why Magnus opened it, not by its instruction.
                let first = || c.opener.as_deref().map(|o| crate::openers::thread_title(s, t, o)).unwrap_or_else(|| w.text(t.seq).to_string());
                if let Some(o) = c.opener.as_deref().filter(|_| c.turn) {
                    opened.insert(c.thread.clone(), (o.clone(), t.task_id.clone()));
                }
                let e = by.entry(c.thread.clone()).or_insert_with(|| (t.created_at, t.created_at, first()));
                if t.created_at < e.0 && c.turn {
                    (e.0, e.2) = (t.created_at, first());
                }
                e.1 = e.1.max(t.created_at);
            }
        });
        // A branch is a thread from the moment it is made, before its first turn.
        self.read(|s| {
            for (id, b) in s.thread_extras.branches().iter().filter(|(_, b)| b.person == person) {
                let e = by.entry(id.clone()).or_insert((b.at, b.at, b.title.clone()));
                (e.0, e.2) = (b.at, b.title.clone());
            }
        });
        // A chat shared on from here lives in its shared place now.
        let mut v: Vec<_> = by.into_iter().filter(|(id, _)| !self.thread_gone(id) && self.read(|s| s.shared.shared_chat(person, id)).is_none()).collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .1));
        v.into_iter()
            .map(|(id, (started, updated, first))| {
                let project = self.read(|s| crate::library::project_ref(s, &id));
                // A channel's conversation is titled by its channel (Telegram).
                let first = self.read(|s| crate::channels::thread_title(s, &id)).map_or(first, String::from);
                let mut t = json!({ "thread": id, "title": first.chars().take(80).collect::<String>(), "started_at": started, "updated_at": updated, "project": project });
                if let Some((o, turn)) = opened.get(&id) {
                    t["opener"] = json!({ "app": o.app, "app_title": o.app_title });
                    t["open_cards"] = json!(self.open_cards(person, &id, turn));
                }
                t
            })
            .collect()
    }

    /// The cards an opener put to the person that still wait on their
    /// answer, as the thread shows them (one deleted from it is not here):
    /// what the empty Tasks and Schedules offer.
    fn open_cards(&self, person: &str, thread: &str, turn: &str) -> Vec<Value> {
        let entries = self.entries_with(person, thread, &Default::default()).unwrap_or_default();
        entries
            .iter()
            .filter(|e| e.kind == Kind::SuggestionCard && e.task_id.as_deref() == Some(turn))
            .filter_map(|e| e.card_data().filter(|d| d.get("state").is_some_and(|s| s == "open")))
            .map(|d| {
                let s = |k: &str| d.get(k).and_then(Value::as_str);
                json!({ "card": d.get("card"), "kind": Kind::SuggestionCard, "title": s("title").filter(|t| !t.is_empty()).or(s("text")) })
            })
            .collect()
    }

    /// The taint of what the thread shows, up to and including entry `upto`
    /// (all of it when none): that of the runs that wrote each entry. The
    /// person's own messages carry none.
    pub fn thread_label(&self, person: &str, thread: &str, upto: Option<&str>) -> Label {
        // Which entries, not what they say: no words are recalled.
        let entries = if self.thread_gone(thread) { vec![] } else { self.entries_with(person, thread, &Default::default()).unwrap_or_default() };
        let end = upto.and_then(|u| entries.iter().position(|e| e.id == u)).map_or(entries.len(), |i| i + 1);
        self.label_of(&entries[..end])
    }

    /// The taint of `entries`: that of the runs that wrote each.
    pub(crate) fn label_of(&self, entries: &[Entry]) -> Label {
        // The person's own messages, and Magnus's openings, carry none.
        let tasks: Vec<String> = entries.iter().filter(|e| !matches!(e.kind, Kind::Message | Kind::Opener)).flat_map(Entry::task_ids).collect();
        self.read(|s| {
            tasks
                .iter()
                .filter_map(|t| s.tasks.get(t).and_then(|t| s.runs.get(&t.run_id)))
                .fold(Label::PRINCIPAL, |l, r| l.join(Label { untrusted: r.untrusted, private: r.private }))
        })
    }

    /// The thread as the model reads it in the next turn: who said what.
    pub(crate) async fn conversation(&self, person: &str, thread: &str) -> Result<Vec<Value>> {
        Ok(Self::transcript_of(&self.thread_entries(person, thread).await?.unwrap_or_default()))
    }

    /// `create_task` from a chat turn: the task starts at once for the
    /// person with its one-line goal, carries the conversation, the turn's
    /// taint and the turn's model, and posts its result to the thread.
    pub(crate) async fn chat_task(self: &Arc<Self>, a: &Action, key: &str) -> Result<(String, bool, Option<Value>)> {
        let text = match crate::task_goal::goal_of(&a.input) {
            Ok(goal) => goal,
            Err(why) => return Ok((why, true, None)),
        };
        let title = a.input["title"].as_str().map(str::trim).unwrap_or_default().to_string();
        if title.is_empty() {
            return Ok(("A task needs a short title. A retry without one will not help.".into(), true, None));
        }
        let Some((task, run)) = self.read(|s| s.runs.get(&a.run).and_then(|r| s.tasks.get(&r.task).map(|t| (t.clone(), r.clone())))) else {
            anyhow::bail!("unknown run {}", a.run)
        };
        if !task.is_chat_turn() {
            return Ok(("Starting a task is for chat.".into(), true, None));
        }
        // The person's authority, a grant of theirs (#235), or a retry's (outcomes.rs).
        let more = match self.task_authority(&run, &task, &a.input, key).await {
            Ok(more) => more,
            Err(why) => return Ok((format!("No task started: {why}."), true, None)),
        };
        let grant = more.grant.clone();
        let task_id = self.task_from_turn(true, &task, &run, key, text.clone(), title.clone(), more).await?;
        let under = grant.as_ref().map(|g| format!(" It runs under the grant {g}.")).unwrap_or_default();
        Ok((
            format!("Started task {task_id} ({title}): {text}. It is in the person's Tasks and will post its result to this thread.{under}"),
            false,
            Some(json!({ "task": task_id, "grant": grant })),
        ))
    }

    /// A task started from a chat turn, once for `key`: for the turn's
    /// person, with the conversation, the turn's taint and model, the
    /// message's files and the thread's project; it posts its result to
    /// the thread. The turn started it itself (`create_task`) when
    /// `delegated`, else the person did, from a card it showed. `more` sets
    /// anything else it starts with.
    #[allow(clippy::too_many_arguments)]
    async fn task_from_turn(self: &Arc<Self>, delegated: bool, task: &Task, run: &Run, key: &str, text: String, title: String, more: Given) -> Result<String> {
        let Some(chat) = task.chat.clone() else { anyhow::bail!("task {} is not from chat", task.task_id) };
        let ids = crate::start::keyed(key);
        let task_id = ids.0.clone();
        if !self.read(|s| s.tasks.contains_key(&task_id)) {
            // Only the person's own message: an opener's or an outcome's text is the server's instruction.
            let asked = self.run_words(run).await?.text(&[crate::run_words::Source::Person]).map(String::from);
            let said: Vec<String> = run.replies.iter().map(|r| r.text()).filter(|t| !t.is_empty()).collect();
            let conversation = crate::task_goal::carried(chat.conversation.clone(), asked, &said.join("\n\n"));
            let origin = match delegated {
                true => Origin::Delegated { thread: chat.thread, turn: run.id.clone(), conversation },
                false => Origin::FromThread { thread: chat.thread, from_run: Some(run.id.clone()), conversation },
            };
            let given = Given {
                label: Some(Label { untrusted: run.untrusted, private: run.private }),
                ids: Some(ids),
                model: Some((run.config.adapter.clone(), run.config.model.clone())),
                // The person's pick holds; on Auto the task has its own chosen (`auto_reasoning`).
                reasoning: run.config.reasoning.clone(),
                title: Some(title),
                // The files of the message that started it; the thread's project comes with the thread.
                files: task.files.clone(),
                ..more
            };
            self.start(Start::new(&run.person, text, origin).given(given)).await?;
        }
        Ok(task_id)
    }

    /// The person who started the thread answers a card: accept (one
    /// action, which grants the work it describes), later ("Not now", which
    /// keeps it to answer again), or decline with their reason. An accepted schedule acts for them (K54),
    /// within the server's per-task budget, and its runs start with the
    /// taint the turn had; an accepted suggestion without timing starts a
    /// task for them as `create_task` would. A task proposal recorded before
    /// rev 140 is answered as a suggestion. A grant card (`propose_grant`, retired in rev 147) is
    /// accepted, with any changes of the person's in `body`, setting the
    /// grant, or declined with their reason (#235).
    pub async fn decide_card(self: &Arc<Self>, person: &str, card: &str, decision: &str, reason: Option<&str>, body: &Value) -> Result<std::result::Result<Value, CardRefusal>> {
        // A welcome card is its Explore item, answered as the item is.
        if let Some(answered) = self.decide_welcome_card(person, card, decision, reason).await? {
            return Ok(answered);
        }
        let _decide = self.decide.lock(&format!("card:{person}")).await;
        let found = self.read(|s| {
            s.runs.values().find_map(|r| {
                let t = s.tasks.get(&r.task).filter(|t| t.is_chat_turn() && t.person == person)?;
                let d = r.results.values().find_map(|res| res.data.clone().filter(|d| d["card"] == card))?;
                Some((t.clone(), r.clone(), d))
            })
        });
        let Some((task, run, d)) = found else { return Ok(Err(CardRefusal::NotFound)) };
        let actor = format!("person:{person}");
        let decision = match (d["grant"] == true, decision) {
            (true, "accept" | "confirm" | "approve") => "grant",
            (true, "decline" | "dismiss") => "decline",
            (true, other) => return Ok(Err(CardRefusal::Invalid(format!("a grant card is accepted or declined (with a reason), not {other}")))),
            (false, "accept" | "confirm" | "approve") => "accept",
            (false, "dismiss") => "decline",
            (false, d) => d,
        };
        // A card put off ("Not now") is kept, to be accepted or declined
        // later (owner, 2026-11-23); one answered any other way is decided.
        let put_off = |s: &crate::state::State| s.arrangements.cards().get(card).map(|c| matches!(c.answer, crate::state::Answer::Later));
        match self.read(put_off) {
            None => {}
            Some(true) if decision != "later" => {}
            Some(_) => return Ok(Err(CardRefusal::Decided)),
        }
        // The card's words are the model's, carrying the turn's taint; a
        // title the person wrote is theirs.
        let turn_label = Label { untrusted: run.untrusted, private: run.private };
        let label_for = || if body["title"].as_str().is_some_and(|t| t.trim() != d["title"].as_str().unwrap_or_default().trim()) { None } else { Some(turn_label) };
        match decision {
            "grant" => {
                let Some(who) = self.person(person) else { return Ok(Err(CardRefusal::NotFound)) };
                let fields = match self.grant_fields(&who, &crate::grants::over(&d, body)) {
                    Ok(f) => f,
                    Err(why) => return Ok(Err(CardRefusal::Invalid(why))),
                };
                // A change to one of theirs keeps its id, while it is still theirs and live.
                let id = match d["replaces"].as_str() {
                    Some(r) if self.read(|s| s.arrangements.grants().get(r).is_some_and(|g| g.person == person && g.revoked.is_none())) => r.to_string(),
                    Some(r) => return Ok(Err(CardRefusal::Invalid(format!("the grant it changes ({r}) was revoked; ask Magnus for a new one")))),
                    None => crate::kernel::new_id("grant"),
                };
                let label = label_for();
                self.set_grant(&actor, person, &id, &fields, Some(card.into()), label).await?;
                Ok(Ok(json!({ "grant": id })))
            }
            "accept" if !crate::suggestions::timed(&d) => {
                let plan = d["plan"].as_str().or(d["text"].as_str()).unwrap_or_default().to_string();
                let title = d["title"].as_str().unwrap_or_default().to_string();
                // The server's per-task budget, never the figure on the card.
                let more = Given { scope: d["scope"].as_str().map(String::from), ..Default::default() };
                let started = self.task_from_turn(false, &task, &run, &format!("card:{card}"), plan, title, more).await?;
                self.emit(&actor, Ev::CardAccepted { card: card.into(), person: person.into(), task: started.clone() }).await?;
                Ok(Ok(json!({ "task": started })))
            }
            "accept" => {
                let id = new_id("sched");
                // No budget of its own: each run takes the server's per-task
                // limit when it fires, never the figure on the card.
                let budget = None;
                let text = d["text"].as_str().unwrap_or_default().to_string();
                let title = d["title"].as_str().map(String::from);
                let system = crate::outcomes::is_heartbeat_text(title.as_deref(), &text);
                self.emit(
                    &actor,
                    Ev::ScheduleSet {
                        id: id.clone(),
                        person: task.person.clone(),
                        text,
                        every_minutes: d["every_minutes"].as_u64().map(|m| m as u32),
                        daily_at: d["daily_at"].as_str().map(String::from),
                        budget,
                        card: Some(card.into()),
                        label: Some(Label { untrusted: run.untrusted, private: run.private }),
                        title,
                        until: serde_json::from_value(d["until"].clone()).ok().flatten(),
                        max_runs: d["max_runs"].as_u64().map(|m| m as u32),
                        // The person agreed to the card's scope, so each run is told it.
                        scope: d["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from),
                        // Its runs post in this conversation (owner, 2026-11-10), except system schedules.
                        thread: if system { None } else { task.chat.as_ref().filter(|c| c.turn).map(|c| c.thread.clone()) },
                        quarantine_schema: None,
                        system,
                    },
                )
                .await?;
                // A schedule confirmed in a project's conversation is in that project.
                if let Some(project) = self.read(|s| s.project_of(&task.chat.as_ref().map(|c| c.thread.clone()).unwrap_or_default())) {
                    self.emit(&actor, Ev::Moved { item: id.clone(), project: Some(project) }).await?;
                }
                Ok(Ok(json!({ "schedule": id })))
            }
            "later" => {
                self.emit(&actor, Ev::CardDeferred { card: card.into(), person: Some(person.into()) }).await?;
                Ok(Ok(json!({})))
            }
            "decline" => {
                let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
                    return Ok(Err(CardRefusal::Invalid("a decline or dismissal needs the person's reason".into())));
                };
                self.emit(&actor, Ev::CardDeclined(crate::events::CardDeclinedPayload { card: card.into(), person: Some(person.into()), reason: Some(reason.into()) })).await?;
                Ok(Ok(json!({})))
            }
            other => Ok(Err(CardRefusal::Invalid(format!("decision is accept (or confirm), later or decline, not {other}")))),
        }
    }
}

/// The kind a card's entry has in the thread. A schedule set up at the
/// person's request shows as set; every other card that is not a grant is a
/// suggestion, including the cards recorded before rev 140: a task proposal,
/// and a schedule card still waiting to be confirmed.
pub(crate) fn card_kind(d: &Value, state: &str) -> &'static str {
    if d["grant"] == true {
        "grant_card"
    } else if d["schedule"].is_string() || (d["suggestion"] != true && d["proposal"] != true && state == "confirmed") {
        "schedule_card"
    } else {
        "suggestion_card"
    }
}

/// A message of Magnus's a run may see among its recent ones.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) struct RecentRun {
    pub at: DateTime<Utc>,
    pub task: Task,
    /// For a result, the run its title may come from.
    pub run: Option<Run>,
    /// An answer in a conversation, or a task's result posted there.
    pub turn: bool,
    pub status: &'static str,
    pub summary: String,
}

/// Magnus's messages to `person` a run may see, newest first, chosen
/// straight from the runs rather than by rebuilding each conversation
/// (review of #245): its answers (chat turns that completed) and its
/// tasks' results, in a conversation of theirs other than `except`, ended
/// before `before`, as their conversations show them (a conversation in
/// the trash, an entry deleted or hidden, a result of a hidden answer, left
/// out). Only those of a run that read nothing from outside the
/// conversation: one carrying untrusted or private content would bring its
/// taint into every later run of theirs. It stops once their text fills
/// `budget`.
#[cfg(test)]
pub(crate) fn recent_runs(s: &crate::state::State, person: &str, except: Option<&str>, before: DateTime<Utc>, budget: usize) -> Vec<RecentRun> {
    let shown = |thread: &str, id: String| !s.thread_extras.hidden(thread).is_some_and(|h| h.contains(&id)) && !s.trash.contains(&id);
    let mut eligible: Vec<(DateTime<Utc>, &Task, &Run)> = s
        .tasks
        .values()
        .filter(|t| t.person == person)
        .filter_map(|t| {
            let c = t.chat.as_ref().filter(|c| Some(c.thread.as_str()) != except)?;
            if s.trash.gone(&c.thread) {
                return None;
            }
            let r = s.runs.get(&t.run_id).filter(|r| !r.untrusted && !r.private)?;
            let at = r.ended_at.filter(|at| *at < before)?;
            let ok = if c.turn {
                r.status == Status::Completed && shown(&c.thread, format!("a:{}", t.task_id))
            } else {
                let origin = c.from_run.as_ref().and_then(|f| s.runs.get(f)).map(|o| format!("a:{}", o.task));
                shown(&c.thread, format!("r:{}", t.task_id)) && origin.is_none_or(|o| shown(&c.thread, o))
            };
            ok.then_some((at, t, r))
        })
        .collect();
    eligible.sort_by_key(|x| std::cmp::Reverse(x.0));
    let mut out = vec![];
    let mut used = 0;
    for (at, t, r) in eligible {
        if used >= budget {
            break;
        }
        let turn = t.is_chat_turn();
        let summary = r.summary.as_deref().unwrap_or_default().trim().to_string();
        if turn && summary.is_empty() {
            continue;
        }
        used += summary.len().max(1);
        out.push(RecentRun { at, task: t.clone(), run: (!turn).then(|| r.clone()), turn, status: crate::api::status_str(r.status), summary });
    }
    out
}

#[cfg(test)]
mod later_tests;

#[cfg(test)]
mod tests {
    use crate::log::Event;
    use crate::state::State;
    use serde_json::json;

    /// Review of #245: the recent messages are chosen newest first and the
    /// choosing stops at the budget, not after every conversation of the
    /// person is rebuilt.
    #[test]
    fn the_recent_messages_are_the_newest_and_their_choice_stops_at_the_budget() {
        let mut s = State::default();
        let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 1, "max_actions": 1, "max_usd": 1.0 }, "verifier": false, "instructions": "", "harness": "" });
        let t0 = chrono::Utc::now();
        let mut seq = 0;
        let mut ev = |at: chrono::DateTime<chrono::Utc>, actor: &str, e: serde_json::Value| {
            seq += 1;
            s.apply(&Event { seq, at, actor: actor.into(), ev: serde_json::from_value(e).unwrap() });
        };
        // Fifty conversations of Carol's, each a 1KB answer, a minute apart, and one of Bob's.
        for i in 0..50i64 {
            let at = t0 + chrono::Duration::minutes(i);
            let chat = json!({ "thread": format!("th{i}"), "turn": true });
            ev(
                at,
                "person:carol",
                json!({ "kind": "task_created", "task": format!("t{i}"), "run": format!("r{i}"), "person": "carol", "text": "Hi.", "config": config, "chat": chat }),
            );
            ev(at, "kernel", json!({ "kind": "completed", "run": format!("r{i}"), "summary": format!("{i:02}{}", "x".repeat(1022)) }));
        }
        ev(
            t0,
            "person:bob",
            json!({ "kind": "task_created", "task": "tb", "run": "rb", "person": "bob", "text": "Hi.", "config": config, "chat": { "thread": "thb", "turn": true } }),
        );
        ev(t0, "kernel", json!({ "kind": "completed", "run": "rb", "summary": "to bob" }));
        let later = t0 + chrono::Duration::hours(1);
        let picked = super::recent_runs(&s, "carol", Some("th49"), later, 16 * 1024);
        let firsts: Vec<String> = picked.iter().map(|r| r.summary[..2].to_string()).collect();
        // The newest sixteen fill 16KB; the one in this conversation is not among them.
        assert_eq!(firsts, (33..49).rev().map(|i| format!("{i:02}")).collect::<Vec<_>>());
        assert!(picked.iter().all(|r| r.turn && r.at < later));
    }
}
