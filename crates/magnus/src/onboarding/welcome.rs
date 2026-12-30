//! The welcome conversation and the discovery after it.
//!
//! Once ever (`openers.rs` says when) Magnus opens one conversation, marked
//! as the welcome, with a chat turn of its own (`instructions/welcome.md`). Its
//! suggestions are `suggestion` items: Explore's For you lists them, and
//! the welcome shows each as a card after its message, grouped "Keep
//! running" (a schedule) or "Hand off now" (one task). Start and Not now on
//! a card answer the item itself, so the two places show one state.
//!
//! Discovery starts as soon as a newcomer (or someone Magnus welcomed) has
//! an app connected that it can read: at the connection on the onboarding's
//! first screen, a sign-in with one connected, or the welcome turn's end,
//! whichever comes first. It is Magnus's own background run
//! (`instructions/discovery.md`), once ever; an app connected in the first
//! week gets a reading of its own after it, one at a time (`readings.rs`).
//! When the first reading ends having proposed what it noticed, the person
//! gets one notice.

use super::readings::{follow_up_ids, Trigger};
use super::{cold_start_key, discovery_ids, is_cold, is_discovery, is_mail_or_calendar, is_welcome_turn, DISCOVERY, DISCOVERY_NOTICE, STILL_READING, YOU_PAGE};
use crate::chat::CardRefusal;
use crate::chat_thread::{Body, Entry, Kind};
use crate::events::{Ev, WelcomeOpenedPayload};
use crate::inbox::Answer;
use crate::kernel::Kernel;
use crate::start::{Given, Origin, Start};
use crate::state::{Item, Run, State, Task};
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// One discovery starts at a time, and one notice is told at a time.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static TELLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What the discovery run is named in the run inspector.
const DISCOVERY_TITLE: &str = "Getting to know you";

/// What the welcome is told of reading their apps, with an app to read and without one.
fn closing(reads: bool) -> String {
    match reads {
        true => format!("Their apps are being read now, and the server ends your welcome with: \"{STILL_READING}\""),
        false => "They have not connected any of their work apps yet. One they connect (their mail, calendar, Asana, Slack or the like) is read to learn how they work.".into(),
    }
}

/// How a welcome card groups: "Keep running" a schedule, "Hand off now" one task.
pub const KEEP_RUNNING: &str = "keep_running";
pub const HAND_OFF: &str = "hand_off";

impl Kernel {
    /// The cold start's opener (`openers::start_opener`, under its lock):
    /// the welcome turn and its mark, in one write.
    pub(crate) async fn open_welcome(self: &Arc<Self>, person: &str, task: String, run: String) -> anyhow::Result<()> {
        let thread = crate::chat::derived("thread", &cold_start_key(person));
        let reads = self.reads_work(person);
        let text = crate::run::WELCOME_INSTRUCTION.replace("{closing}", &closing(reads));
        let origin = Origin::Welcome { thread: thread.clone() };
        let mut ready = self.admit(Start::new(person, text, origin).given(Given { ids: Some((task, run)), ..Default::default() })).await?;
        let task = ready.task.clone();
        ready.after("kernel", Ev::WelcomeOpened(WelcomeOpenedPayload { person: person.into(), thread, task, reads }));
        self.go(ready).await?;
        Ok(())
    }

    /// Whether the person has a mail or calendar app connected now: a
    /// sign-in at the cold start then opens the welcome.
    pub(crate) fn has_mail_or_calendar(&self, person: &str) -> bool {
        self.all_connectors().into_iter().any(|(c, _)| is_mail_or_calendar(&c.name) && self.connected(&c, person))
    }

    /// A sign-in or an app's connection: a discovery that is due
    /// (`discovery_waits`) starts now, beside the welcome if that opens
    /// too; or the connected app's own reading, when that is due.
    pub(crate) fn discover_if_due(self: &Arc<Self>, person: &str, trigger: Trigger) {
        let app = match trigger {
            Trigger::Connected(app) => Some(app.to_string()),
            _ => None,
        };
        if !self.reads_work(person) || (app.is_none() && !self.read(|s| discovery_waits(s, person))) {
            return;
        }
        let (k, person) = (self.clone(), person.to_string());
        tokio::spawn(async move {
            let trigger = app.as_deref().map_or(Trigger::SignIn, Trigger::Connected);
            if let Err(e) = k.start_discovery(&person, trigger).await {
                tracing::warn!("could not start discovery for {person}: {e:#}");
            }
        });
    }

    /// After a run ends: the welcome's end starts a discovery not started
    /// yet; a reading's end tells the person what it noticed and starts
    /// the next app's reading, if one is due.
    pub(crate) async fn onboarding_after_end(self: &Arc<Self>, run: &str) -> anyhow::Result<()> {
        let Some((person, welcome, discovery)) = self.read(|s| {
            let r = s.runs.get(run).filter(|r| r.status.terminal())?;
            Some((r.person.clone(), is_welcome_turn(s, run), is_discovery(r)))
        }) else {
            return Ok(());
        };
        if welcome {
            self.start_discovery(&person, Trigger::SignIn).await?;
        }
        if discovery {
            self.tell_discovery(run).await?;
            self.start_discovery(&person, Trigger::Ended).await?;
        }
        Ok(())
    }

    /// The person's discovery, once ever, when it is due, with an app to
    /// read; once it started, the reading of one app connected after it,
    /// when that is due (`follow_up_due`). What a reading may propose about
    /// the company is for an owner or admin alone.
    pub(crate) async fn start_discovery(self: &Arc<Self>, person: &str, trigger: Trigger<'_>) -> anyhow::Result<()> {
        if !self.cfg.proposals.openers || self.read(|s| s.vault.kill_switch()) || !self.reads_work(person) {
            return Ok(());
        }
        let _one = STARTING.lock().await;
        let first = self.read(|s| discovery_waits(s, person));
        let due = if first { None } else { self.follow_up_due(person, trigger) };
        let (ids, title, only) = match (first, due) {
            (true, _) => (discovery_ids(person), DISCOVERY_TITLE.to_string(), None),
            (false, Some((app, called))) => (follow_up_ids(person, &app), format!("{DISCOVERY_TITLE}: {called}"), Some(called)),
            (false, None) => return Ok(()),
        };
        let given = Given { ids: Some(ids), title: Some(title), ..Default::default() };
        let company = if self.administers(person).await { crate::run::DISCOVERY_COMPANY } else { crate::run::DISCOVERY_NO_COMPANY };
        let mut text = crate::run::DISCOVERY_INSTRUCTION.replace("{company}", company.trim_end());
        if let Some(app) = only {
            text = format!("{}\n\n{text}", crate::run::DISCOVERY_APP.trim_end().replace("{app}", &app));
        }
        // Magnus's own background work, as a review is: no conversation.
        match self.start(Start::new(person, text, Origin::Background).given(given)).await {
            Err(e) if !crate::halts::is_refusal(&e) => Err(e),
            _ => Ok(()),
        }
    }

    /// Once discovery ended having noticed something or prepared a private
    /// draft/artifact: one notice leading to the You page or Briefing. In quiet
    /// hours it waits to ping until they end, as an interruption does. Sent once
    /// ever, whichever end calls it; none when nothing was noticed or prepared.
    pub(crate) async fn tell_discovery(&self, run: &str) -> anyhow::Result<()> {
        let _one = TELLING.lock().await;
        let Some((person, n, prepared)) = self.read(|s| {
            let r = s.runs.get(run).filter(|r| is_discovery(r) && r.status.terminal())?;
            let told = s.inbox.items().values().any(|i| i.person == r.person && i.kind == "notice" && i.details["reason"] == DISCOVERY);
            let n = s.onboarding.noticed_of(&r.person).filter(|x| x.run == run).count();
            let staged = s.staged.open_for(&r.person).into_iter().filter(|st| st.run == run).count();
            let artifacts = s.artifacts_of(&r.person).into_iter().filter(|a| a.versions.iter().any(|m| m.run.as_deref() == Some(run))).count();
            let prepared = staged + artifacts;
            (!told && (n > 0 || prepared > 0)).then(|| (r.person.clone(), n, prepared))
        }) else {
            return Ok(());
        };
        let at = self.notify_due(&person);
        let (summary, link) = if prepared > 0 {
            let drafts_msg = format!("Magnus prepared {prepared} ready-to-review draft{} from your connected apps", if prepared == 1 { "" } else { "s" });
            (drafts_msg, "#/briefing")
        } else {
            (DISCOVERY_NOTICE.to_string(), YOU_PAGE)
        };
        let details = json!({ "reason": DISCOVERY, "run": run, "noticed": n, "prepared": prepared, "link": link, "notify_at": at.to_rfc3339() });
        // The kernel's own notice, of no task, as the ideas notice is.
        let notice = self.notice_to(None, None, person, summary, details);
        self.emit("kernel", notice).await?;
        Ok(())
    }

    /// The welcome's cards, after its message: its suggestion items, in the
    /// order it made them, each in its group. None for any other turn.
    pub(crate) fn welcome_cards(&self, person: &str, t: &Task, r: &Run) -> Vec<Entry> {
        self.read(|s| {
            if !s.onboarding.welcome(person).is_some_and(|w| w.task == t.task_id) {
                return vec![];
            }
            let mut items: Vec<&Item> = s.inbox.items().values().filter(|i| i.person == person && i.kind == "suggestion" && i.run.as_deref() == Some(r.id.as_str())).collect();
            items.sort_by_key(|i| i.created_at);
            items.into_iter().map(|i| card(s, t, r, i)).collect()
        })
    }

    /// The welcome's message ends saying Magnus reads on, whatever the
    /// model wrote, when there was mail or a calendar to read.
    pub(crate) fn end_welcome(&self, t: &Task, e: &mut Entry) {
        if e.kind != Kind::Answer || !self.read(|s| s.onboarding.welcome(&t.person).is_some_and(|w| w.task == t.task_id && w.reads)) {
            return;
        }
        if let Body::Said(c) = &mut e.body {
            if !c.text.trim_end().ends_with(STILL_READING) {
                c.text = format!("{}\n\n{STILL_READING}", c.text.trim_end()).trim_start().to_string();
            }
        }
    }

    /// A welcome card answered: Start accepts its item, Not now puts it off
    /// (it stays in For you), and Decline dismisses it. None when `card`
    /// is no welcome card of the person's. Called before `decide_card`
    /// takes the decision lock, which `respond` takes itself.
    pub(crate) async fn decide_welcome_card(
        self: &Arc<Self>,
        person: &str,
        card: &str,
        decision: &str,
        reason: Option<&str>,
    ) -> anyhow::Result<Option<Result<Value, CardRefusal>>> {
        let Some(item) = self.read(|s| welcome_item(s, person, card)) else { return Ok(None) };
        let Some(p) = self.person(person) else { return Ok(Some(Err(CardRefusal::NotFound))) };
        let body = match decision {
            "accept" | "confirm" | "approve" => json!({ "decision": "accept" }),
            "later" => {
                if item.resolution.is_some() {
                    return Ok(Some(Err(CardRefusal::Decided)));
                }
                self.emit(&format!("person:{person}"), Ev::CardDeferred { card: item.id.clone(), person: Some(person.into()) }).await?;
                return Ok(Some(Ok(json!({ "item": item.id }))));
            }
            "decline" | "dismiss" => json!({ "decision": "dismiss", "text": reason }),
            other => return Ok(Some(Err(CardRefusal::Invalid(format!("decision is accept, later or decline, not {other}"))))),
        };
        Ok(Some(match self.respond(&p, &item.id, &body).await? {
            Answer::Ok => Ok(json!({ "item": item.id })),
            Answer::Started(task) => Ok(json!({ "item": item.id, "task": task })),
            Answer::NotFound => Err(CardRefusal::NotFound),
            Answer::Conflict(_) => Err(CardRefusal::Decided),
            Answer::Forbidden(m) => Err(CardRefusal::Invalid(m.into())),
            Answer::Invalid(m) => Err(CardRefusal::Invalid(m)),
        }))
    }
}

/// Whether the person's discovery is due: none started yet, and they are
/// new here (nothing of theirs yet) or Magnus welcomed them. Someone already
/// at work here when discovery came is not read through at their next
/// sign-in.
fn discovery_waits(s: &State, person: &str) -> bool {
    !s.tasks.contains_key(&discovery_ids(person).0) && (s.onboarding.welcome(person).is_some() || is_cold(s, person))
}

/// The person's suggestion item `id`, when their welcome made it.
fn welcome_item(s: &State, person: &str, id: &str) -> Option<Item> {
    let i = s.inbox.items().get(id).filter(|i| i.person == person && i.kind == "suggestion")?;
    is_welcome_turn(s, i.run.as_deref()?).then(|| i.clone())
}

/// One item as a card of the welcome: the suggestion's fields, its answer,
/// and its group.
fn card(s: &State, t: &Task, r: &Run, i: &Item) -> Entry {
    let mut e = i.details.clone();
    let (state, reason) = match i.resolution.as_ref() {
        Some((decision, _, _, _)) if decision == "accept" => ("confirmed", Value::Null),
        Some((_, _, text, _)) => ("declined", json!(text)),
        None if s.arrangements.cards().get(&i.id).is_some_and(|c| matches!(c.answer, crate::state::Answer::Later)) => ("later", Value::Null),
        None => ("open", Value::Null),
    };
    e["card"] = json!(i.id);
    e["item"] = json!(i.id);
    e["state"] = json!(state);
    e["reason"] = reason;
    e["group"] = json!(if crate::suggestions::timed(&i.details) { KEEP_RUNNING } else { HAND_OFF });
    e["acts_for"] = json!(t.person);
    e["taint"] = json!({ "untrusted": r.untrusted, "private": r.private });
    let fields = match e {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    Entry::card(format!("c:{}", i.id), Kind::SuggestionCard, t.task_id.clone(), fields)
}
