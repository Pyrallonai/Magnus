//! Approved plans (decisions/2026-11-29-open-work-and-approved-plans.md): a
//! message Magnus plans to send later, staged like any send, with its time
//! and whether a reply first stops it.
//!
//! The person's Approve is their approval of exactly that message. At its
//! time the server reads where it goes again and sends it only if that is
//! still what was staged (`send::send_staged`, through the gate as a staged
//! Send is). What stops a plan is a reply: the one its open work waits on,
//! or one on its own thread or from one of its recipients. Such a plan goes
//! only after a poll of every read its reply could come in began past its
//! time and answered: a reply that came first stops it there
//! (`plans_replied`), and wakes the work. When no such poll answers in
//! `PLAN_UNREAD_WAIT_MINUTES`, the person decides.

use super::send::{Claim, Sent};
use super::{Change, Resolution, StageMeta, StagedItem};
use crate::boundary::Action;
use crate::commitments::parse_by_in_zone;
use crate::events::Ev;
use crate::kernel::Kernel;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

/// The furthest ahead a send may be planned, in days.
const PLAN_AHEAD_MAX_DAYS: i64 = 60;

/// How long past its time a plan a reply could stop waits for the reads
/// that would show the reply, in minutes: several of the slowest polls.
const PLAN_UNREAD_WAIT_MINUTES: i64 = 60;

/// Where each recipient of a planned send came from, on its card.
const PLANNED: &str = "a send Magnus planned for later";

/// When a staged send goes, and what stops it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub at: DateTime<Utc>,
    /// A reply first stops it: the one its work waits on, or one on its
    /// thread or from one of its recipients.
    #[serde(default)]
    pub unless_reply: bool,
    /// The app's thread a reply comes on, when known.
    #[serde(default)]
    pub thread: Option<String>,
    /// The open work it carries on.
    #[serde(default)]
    pub work: Option<String>,
    /// Who approved it (`person:{id}`): nothing goes until they have.
    #[serde(default)]
    pub approved_by: Option<String>,
}

impl super::Ledger {
    /// Approved plans whose time has come, not yet resolved.
    pub(crate) fn plans_due(&self, now: DateTime<Utc>) -> Vec<StagedItem> {
        self.items.values().filter(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.approved_by.is_some() && p.at <= now)).cloned().collect()
    }

    /// The person's open plans a reply stops, staged at or before `before`.
    fn stoppable(&self, person: &str, before: DateTime<Utc>) -> Vec<StagedItem> {
        self.items.values().filter(|i| i.person == person && i.resolution.is_none() && i.created_at <= before && i.plan.as_ref().is_some_and(|p| p.unless_reply)).cloned().collect()
    }

    /// The open plans that carry on `work`.
    pub(crate) fn plans_of_work(&self, work: &str) -> Vec<&StagedItem> {
        self.items.values().filter(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.work.as_deref() == Some(work))).collect()
    }

    /// The plans of `work` a reply stopped.
    pub(crate) fn stopped_plans_of(&self, work: &str) -> Vec<&StagedItem> {
        self.items.values().filter(|i| i.resolution == Some(Resolution::Replied) && i.plan.as_ref().is_some_and(|p| p.work.as_deref() == Some(work))).collect()
    }
}

/// A plan's words for the model and the card: when it goes, and what stops it.
pub fn plan_words(p: &Plan) -> String {
    let at = p.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    if p.unless_reply {
        format!("at {at}, unless a reply comes first")
    } else {
        format!("at {at}")
    }
}

/// The product a tool of an app that holds several is of: `gmail` of
/// `gmail_search_threads`.
fn product(remote: &str) -> &str {
    remote.split('_').next().unwrap_or_default()
}

/// Of an app's polled reads (each with whether it ever answered), those a
/// reply to a send of `sent` could come in. The send's own product always
/// is; another is once it has answered, so an app's part the person never
/// had holds nothing back. All of them when that leaves none.
fn reply_reads(polled: Vec<(String, bool)>, sent: Option<&str>) -> Vec<String> {
    let wanted = |(tool, answered): &(String, bool)| *answered || sent.is_some_and(|s| product(s) == product(tool));
    let any = polled.iter().any(wanted);
    polled.into_iter().filter(|r| !any || wanted(r)).map(|(tool, _)| tool).collect()
}

impl Kernel {
    /// `plan_send`: stage a message to go later, once the person approves it.
    pub(crate) async fn plan_send_tool(&self, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let no = |why: String| Ok((format!("Not planned: {why}."), true, None));
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else { anyhow::bail!("no such run") };
        let Some(person) = self.person(&run.person) else { anyhow::bail!("no such person") };
        let tool = a.input["tool"].as_str().map(str::trim).unwrap_or_default();
        let input = a.input["input"].clone();
        if !input.is_object() {
            return no("input is the send's own input, an object".into());
        }
        let Some(f) = crate::boundary::facts(self, tool) else {
            return no(format!("{tool:?} is not a tool you can use"));
        };
        let Some(kind) = super::classify_stageable(&f.app, tool, f.risk, &input) else {
            return no(format!("{tool} is not a message: only a mail, calendar or chat send is planned"));
        };
        let zone = self.read(|s| s.identity.zone(&run.person));
        let now = Utc::now();
        let at = match parse_by_in_zone(a.input["at"].as_str().unwrap_or_default(), zone, now) {
            Ok(Some(t)) => match DateTime::parse_from_rfc3339(&t) {
                Ok(t) => t.to_utc(),
                Err(_) => return no("at is a time of day as well as a date: say when it goes".into()),
            },
            Ok(None) => return no("at says when it goes".into()),
            Err(why) => return no(why),
        };
        if at <= now {
            return no("at has passed: a send for now is the tool itself".into());
        }
        if at > now + Duration::days(PLAN_AHEAD_MAX_DAYS) {
            return no(format!("at is more than {PLAN_AHEAD_MAX_DAYS} days away"));
        }
        let unless_reply = a.input["unless_reply"].as_bool().unwrap_or(false);
        let thread = a.input["thread"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from);
        let work = self.plan_work(&run, a.input["work"].as_str());
        if unless_reply && self.reply_apps(&run.person, &f.app, work.as_deref()).is_empty() {
            return no(format!(
                "a reply stops a plan only in a watched app, and neither {} nor the app its open work waits in is watched for this person: plan it without unless_reply",
                f.app
            ));
        }
        let send = Action { run: a.run.clone(), call_id: a.call_id.clone(), step_id: a.step_id.clone(), tool: tool.to_string(), input, issuer: a.issuer };
        let shown = match self.read_destinations(&send, &f, &run, &person).await {
            Ok(s) => s,
            Err(why) => return no(why),
        };
        let dests = self.destinations_of(&send, &f, shown.as_ref());
        let waits = work.as_ref().is_some_and(|w| self.read(|s| s.open_work.get(w).is_some_and(|i| i.waiting_app.is_some())));
        if unless_reply && !waits && dests.is_empty() && thread.is_none() {
            return no("nothing says whose reply stops it: give the thread, or record the work it carries on as waiting on that reply".into());
        }
        let plan = Plan { at, unless_reply, thread, work, approved_by: None };
        let words = plan_words(&plan);
        let id = self.stage_item(&send, &run, &f, shown.as_ref(), StageMeta { kind, dests: &dests, reason: PLANNED, plan: Some(plan) }).await?;
        Ok((
            format!("Planned {id}: it is held for the person to approve, and once they have it goes {words}. Nothing went out yet, and nothing else waits on it."),
            false,
            Some(json!({ "id": id, "at": at })),
        ))
    }

    /// The open work a plan carries on: the one named, else the one open
    /// where the run works.
    fn plan_work(&self, run: &crate::state::Run, named: Option<&str>) -> Option<String> {
        let thread = self.read(|s| s.tasks.get(&run.task).and_then(|t| t.chat.as_ref().map(|c| c.thread.clone())));
        self.read(|s| {
            let open: Vec<&crate::open_work::Item> = s.open_work.open_of(&run.person).collect();
            if let Some(id) = named.map(str::trim).filter(|i| !i.is_empty()) {
                return open.iter().find(|i| i.id == id).map(|i| i.id.clone());
            }
            match open.iter().filter(|i| i.concerns(&run.id, &run.task, thread.as_deref())).collect::<Vec<_>>().as_slice() {
                [one] => Some(one.id.clone()),
                _ => None,
            }
        })
    }

    /// Whether one of the person's apps named `app` is watched by a poll.
    fn watched_app(&self, person: &str, app: &str) -> bool {
        self.cfg.proactive.on
            && self.connectors().iter().any(|c| crate::open_work::same_app(Some(&c.name), app) && self.connected(c, person) && c.watch.iter().any(|w| w.poll_minutes.is_some()))
    }

    /// The watched apps a reply that stops a plan comes in: its own app,
    /// and the one its open work waits in.
    fn reply_apps(&self, person: &str, app: &str, work: Option<&str>) -> Vec<String> {
        let waits = work.and_then(|w| self.read(|s| s.open_work.get(w).and_then(|i| i.waiting_app.clone())));
        let mut apps: Vec<String> = [Some(app.to_string()), waits].into_iter().flatten().filter(|a| self.watched_app(person, a)).collect();
        apps.dedup();
        apps
    }

    /// Whether every read of `apps` a reply to `item` could come in was
    /// polled from `t` on, and answered.
    fn replies_read(&self, item: &StagedItem, apps: &[String], t: DateTime<Utc>) -> bool {
        let sent = item.tool.split_once("__").map_or(item.tool.as_str(), |(_, r)| r);
        self.connectors().iter().filter(|c| apps.iter().any(|a| crate::open_work::same_app(Some(&c.name), a))).all(|c| {
            let polled = c.watch.iter().filter(|w| w.poll_minutes.is_some());
            let polled = polled.map(|w| (w.tool.clone(), self.read(|s| s.watch.window(&item.person, &c.name, &w.tool).is_some()))).collect();
            let own = crate::open_work::same_app(Some(&c.name), &item.app).then_some(sent);
            reply_reads(polled, own).iter().all(|tool| self.answered_polls.past(&item.person, &c.name, tool, t))
        })
    }

    /// Send the approved plans whose time has come. One a reply could stop
    /// waits for its reads (`replies_read`). One whose destination
    /// changed is staged again; one that cannot go goes back to the person
    /// as a plain staged send.
    pub async fn send_planned(self: &Arc<Self>, now: DateTime<Utc>) {
        let due = self.read(|s| s.staged.plans_due(now));
        for item in due {
            let Some(plan) = item.plan.clone() else { continue };
            let Some(by) = plan.approved_by.clone() else { continue };
            if plan.unless_reply {
                let apps = self.reply_apps(&item.person, &item.app, plan.work.as_deref());
                if apps.is_empty() || !self.replies_read(&item, &apps, plan.at) {
                    let waited = now - plan.at.max(self.answered_polls.since);
                    // Nothing can see a reply any more: the person decides.
                    if apps.is_empty() || waited >= Duration::minutes(PLAN_UNREAD_WAIT_MINUTES) {
                        tracing::warn!("planned send {} did not go: no read could show whether a reply came first", item.id);
                        if let Err(e) = self.emit("kernel", Ev::Staged(Change::Unplanned { id: item.id.clone() })).await {
                            tracing::warn!("planned send {} left planned: {e:#}", item.id);
                        }
                    }
                    continue;
                }
            }
            let Some(_one) = Claim::take(&item.id) else { continue };
            let still = self.read(|s| s.staged.get(&item.id).cloned()).filter(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.approved_by.is_some()));
            let Some(item) = still else { continue };
            let id = item.id.clone();
            let change = match Box::pin(self.send_staged(&item, &by)).await {
                Ok(Sent::Done) => Change::Resolved { id, outcome: Resolution::Sent, by: by.clone(), grant_id: None },
                Ok(Sent::Changed(_)) => Change::Resolved { id, outcome: Resolution::Edited, by: "kernel".into(), grant_id: None },
                Ok(Sent::NotDone(why)) => {
                    tracing::warn!("planned send {id} did not go: {why}");
                    Change::Unplanned { id }
                }
                Err(e) => {
                    tracing::warn!("planned send {id} did not go: {e:#}");
                    Change::Unplanned { id }
                }
            };
            if let Err(e) = self.emit("kernel", Ev::Staged(change)).await {
                tracing::warn!("planned send {} not recorded: {e:#}", item.id);
            }
        }
    }

    /// The plans a watched read's new items in `app` stop: a reply its
    /// work waits on (`replied`, the work each new item answers), or one on
    /// its own thread or from one of its recipients. Returns the open work
    /// each stopped plan carries on, with the new item's id. An error when
    /// one could not be stopped: these items are to be matched again.
    pub(crate) async fn plans_replied(
        &self,
        person: &str,
        app: &str,
        news: &[(String, Value)],
        replied: &[(String, String)],
        before: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, String)>> {
        let Some(before) = before else { return Ok(vec![]) };
        let plans = self.read(|s| s.staged.stoppable(person, before));
        let mut woke = vec![];
        for item in plans {
            let Some(plan) = &item.plan else { continue };
            let from: Vec<&str> = item.provenance.iter().map(|p| p.destination.as_str()).collect();
            let own = || {
                crate::open_work::same_app(Some(&item.app), app)
                    .then(|| {
                        news.iter().find(|(_, new)| {
                            (plan.thread.is_some() && crate::open_work::is_reply(new, plan.thread.as_deref(), "")) || from.iter().any(|f| crate::open_work::is_reply(new, None, f))
                        })
                    })
                    .flatten()
                    .map(|(id, _)| id.clone())
            };
            let by_work = plan.work.as_ref().and_then(|w| replied.iter().find(|(r, _)| r == w)).map(|(_, f)| f.clone());
            let Some(fresh) = by_work.or_else(own) else {
                continue;
            };
            let Some(_one) = Claim::take(&item.id) else { anyhow::bail!("planned send {} is being decided", item.id) };
            let open = self.read(|s| s.staged.get(&item.id).is_some_and(|i| i.resolution.is_none()));
            if !open {
                continue;
            }
            let stop = Change::Resolved { id: item.id.clone(), outcome: Resolution::Replied, by: "kernel".into(), grant_id: None };
            self.emit("kernel", Ev::Staged(stop)).await?;
            if let Some(w) = &plan.work {
                woke.push((w.clone(), fresh.clone()));
            }
        }
        Ok(woke)
    }

    /// Discard the open plans of work that closed: what they carried on is over.
    pub(crate) async fn close_plans_of(&self, work: &str) {
        let ids: Vec<String> = self.read(|s| s.staged.plans_of_work(work).into_iter().map(|i| i.id.clone()).collect());
        for id in ids {
            let Some(_one) = Claim::take(&id) else { continue };
            let close = Change::Resolved { id: id.clone(), outcome: Resolution::Discarded, by: "kernel".into(), grant_id: None };
            if let Err(e) = self.emit("kernel", Ev::Staged(close)).await {
                tracing::warn!("plan {id} of closed work {work} left open: {e:#}");
            }
        }
    }

    /// The person approves a plan as it stands (`input`, `hash`): it goes at its time.
    pub(crate) async fn approve_plan(&self, item: &StagedItem, by: &str, edited: bool) -> Result<Value> {
        let Some(plan) = &item.plan else { anyhow::bail!("{} is no plan", item.id) };
        let approve = Change::Approved { id: item.id.clone(), by: by.to_string(), input: edited.then(|| item.input.clone()), hash: edited.then(|| item.hash.clone()).flatten() };
        self.emit(by, Ev::Staged(approve)).await?;
        Ok(json!({ "id": item.id, "outcome": Value::Null, "approved": true, "at": plan.at, "sent": false, "executed": false }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::staging::{Ledger, StageKind};

    fn item(id: &str, plan: Option<Plan>) -> StagedItem {
        StagedItem {
            id: id.into(),
            run: "r1".into(),
            task: "t1".into(),
            person: "sam".into(),
            tool: "gmail__send_message".into(),
            app: "gmail".into(),
            app_title: None,
            account: None,
            kind: StageKind::NativeDraft { draft_id: None },
            sentence: "s".into(),
            input: json!({ "to": "jaz@example.com" }),
            shown: None,
            provenance: vec![],
            created_at: Utc::now() - Duration::hours(1),
            resolution: None,
            grant_id: None,
            hash: Some("h1".into()),
            plan,
        }
    }

    fn plan(at: DateTime<Utc>) -> Plan {
        Plan { at, unless_reply: true, thread: Some("18c2".into()), work: Some("work_1".into()), approved_by: None }
    }

    #[test]
    fn a_plan_goes_only_once_approved_and_its_time_has_come() {
        let mut l = Ledger::default();
        let now = Utc::now();
        l.apply(&Change::Created(Box::new(item("st1", Some(plan(now - Duration::minutes(1)))))));
        l.apply(&Change::Created(Box::new(item("st2", Some(plan(now + Duration::hours(1)))))));
        l.apply(&Change::Created(Box::new(item("st3", None))));
        assert!(l.plans_due(now).is_empty(), "nothing goes before the person approves it");
        for id in ["st1", "st2", "st3"] {
            l.apply(&Change::Approved { id: id.into(), by: "person:sam".into(), input: None, hash: None });
        }
        let due: Vec<String> = l.plans_due(now).into_iter().map(|i| i.id).collect();
        assert_eq!(due, vec!["st1".to_string()]);
        assert_eq!(l.plans_of_work("work_1").len(), 2);
        l.apply(&Change::Resolved { id: "st1".into(), outcome: Resolution::Replied, by: "kernel".into(), grant_id: None });
        assert!(l.plans_due(now).is_empty());
        assert_eq!(l.stopped_plans_of("work_1").len(), 1);
    }

    #[test]
    fn an_edited_approval_keeps_what_was_approved_and_unplanned_is_a_plain_send() {
        let mut l = Ledger::default();
        l.apply(&Change::Created(Box::new(item("st1", Some(plan(Utc::now()))))));
        l.apply(&Change::Approved { id: "st1".into(), by: "person:sam".into(), input: Some(json!({ "to": "emely@example.com" })), hash: Some("h2".into()) });
        let i = l.get("st1").unwrap();
        assert_eq!(i.input["to"], "emely@example.com");
        assert_eq!(i.hash.as_deref(), Some("h2"));
        assert_eq!(i.plan.as_ref().and_then(|p| p.approved_by.as_deref()), Some("person:sam"));
        l.apply(&Change::Unplanned { id: "st1".into() });
        assert!(l.get("st1").unwrap().plan.is_none());
        assert_eq!(l.open_for("sam").len(), 1, "it stays for the person to send");
    }

    #[test]
    fn a_reply_is_looked_for_where_it_could_come() {
        let google = |chat| vec![("gmail_search_threads".to_string(), true), ("chat_search_conversations".to_string(), chat)];
        assert_eq!(reply_reads(google(false), Some("gmail_send")), vec!["gmail_search_threads"], "chat the person never had holds nothing back");
        assert_eq!(reply_reads(google(true), Some("gmail_send")).len(), 2);
        let unread = vec![("gmail_search_threads".to_string(), false), ("chat_search_conversations".to_string(), true)];
        assert_eq!(reply_reads(unread, Some("gmail_send")).len(), 2, "the send's own mail is read, answered before or not");
        assert_eq!(reply_reads(vec![("search_messages".to_string(), false)], Some("post_message")), vec!["search_messages"]);
    }

    #[test]
    fn a_plans_words_say_when_and_what_stops_it() {
        let at = DateTime::parse_from_rfc3339("2026-12-04T09:00:00Z").unwrap().to_utc();
        assert_eq!(plan_words(&plan(at)), "at 2026-12-04T09:00:00Z, unless a reply comes first");
        assert_eq!(plan_words(&Plan { unless_reply: false, ..plan(at) }), "at 2026-12-04T09:00:00Z");
    }
}
