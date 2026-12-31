//! Approved plans (decisions/2026-11-29-open-work-and-approved-plans.md): a
//! message Magnus plans to send later, staged like any send, with its time
//! and whether a reply first stops it.
//!
//! The person's Approve is their approval of exactly that message. At its
//! time the server reads where it goes again and sends it only if that is
//! still what was staged (`send::send_staged_authorized`, through the gate as a staged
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

/// Persistent hold recorded on a conditional plan when automatic release is
/// suspended (missing eligible source or verification deadline elapsed without
/// a certified negative coverage proof). Never converts the condition into
/// plain unconditional send authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanHold {
    /// Machine-readable reason (`missing_source`, `unsupported_predicate`).
    pub reason: String,
    /// When automatic release was suspended.
    pub held_at: DateTime<Utc>,
    /// Initial unattended-wait deadline (`plan.at + 60m`) persisted so
    /// restarts cannot extend it.
    pub deadline_at: DateTime<Utc>,
}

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
    /// Set once unattended automatic release is suspended on a conditional plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<PlanHold>,
    /// True when the person requested "no reply before dispatch" rather than a
    /// fixed cutoff at `at` (maps to `CutoffRule::BeforeDispatch`, Revision 2 §1.2).
    #[serde(default)]
    pub before_dispatch: bool,
}

impl super::Ledger {
    /// Approved plans whose time has come, not yet resolved and not held.
    pub(crate) fn plans_due(&self, now: DateTime<Utc>) -> Vec<StagedItem> {
        self.items.values().filter(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.approved_by.is_some() && p.hold.is_none() && p.at <= now)).cloned().collect()
    }

    /// The person's open plans a reply stops, staged at or before `before`.
    /// Held conditional plans remain stoppable by a late qualifying reply.
    /// Open conditional (`unless_reply`) plans created at or before `before`.
    pub(crate) fn stoppable(&self, person: &str, before: DateTime<Utc>) -> Vec<StagedItem> {
        self.items.values().filter(|i| i.person == person && i.resolution.is_none() && i.created_at <= before && i.plan.as_ref().is_some_and(|p| p.unless_reply)).cloned().collect()
    }

    /// Pure match of stoppable conditional plans AND pending mail/chat grace-window
    /// reservations against `news` and matched open-work `replied` pairs, returning
    /// `(staged_id, work_id, fresh_source_id)`.
    pub(crate) fn matching_plan_hits(
        &self,
        person: &str,
        app: &str,
        news: &[(String, Value)],
        replied: &[(String, String)],
        before: DateTime<Utc>,
    ) -> Vec<(String, Option<String>, String)> {
        let mut out = Vec::new();
        for item in self.stoppable(person, before) {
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
            if let Some(fresh) = by_work.or_else(own) {
                out.push((item.id.clone(), plan.work.clone(), fresh));
            }
        }
        // Phase 2B: an incoming reply from the recipient/thread during an active
        // mail or chat undo grace window also cancels the pending dispatch.
        for item in self.items.values() {
            if item.person != person || item.resolution.is_some() || item.created_at > before || item.plan.is_some() {
                continue;
            }
            let is_pending_grace = item.reservation.as_ref().is_some_and(|r| r.unconditional && r.dispatch_at.is_some() && !r.cancelled && !r.consumed);
            if !is_pending_grace {
                continue;
            }
            let is_mail_or_chat = match &item.kind {
                super::StageKind::NativeDraft { .. } => true,
                super::StageKind::MagnusHeld => matches!(
                    item.app.as_str(),
                    "google" | "microsoft" | "gmail" | "outlook" | "google-workspace" | "microsoft-365" | "mail" | "email" | "slack" | "msteams" | "telegram" | "whatsapp"
                ),
                super::StageKind::CalendarSilentEvent => false,
            };
            if !is_mail_or_chat || !crate::open_work::same_app(Some(&item.app), app) {
                continue;
            }
            let item_thread = item
                .input
                .get("thread_id")
                .or_else(|| item.input.get("conversation_id"))
                .or_else(|| item.input.get("thread"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let from: Vec<&str> = item.provenance.iter().map(|p| p.destination.as_str()).collect();
            let hit = news
                .iter()
                .find(|(_, new)| (item_thread.is_some() && crate::open_work::is_reply(new, item_thread, "")) || from.iter().any(|f| crate::open_work::is_reply(new, None, f)));
            if let Some((fresh, _)) = hit {
                if !out.iter().any(|(id, _, _)| id == &item.id) {
                    out.push((item.id.clone(), None, fresh.clone()));
                }
            }
        }
        out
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

/// Initial unattended-wait deadline for a conditional plan: fixed from `at` so
/// process restarts cannot extend it.
pub(crate) fn conditional_deadline(at: DateTime<Utc>) -> DateTime<Utc> {
    at + Duration::minutes(PLAN_UNREAD_WAIT_MINUTES)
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
        let before_dispatch = unless_reply && a.input["before_dispatch"].as_bool().unwrap_or(false);
        let thread = a.input["thread"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from);
        let work = self.plan_work(&run, a.input["work"].as_str());
        if before_dispatch {
            return no("strict before_dispatch conditional sending is not supported by any connected source".into());
        }
        if unless_reply {
            let reply_apps = self.reply_apps(&run.person, &f.app, work.as_deref());
            if reply_apps.is_empty() {
                return no(format!("strict reply monitoring requires a watched source, and neither {} nor the app its open work waits in is watched for this person", f.app));
            }
            if !self.strict_conditional_supported(&run.person, &f.app, work.as_deref()) {
                return no(format!(
                    "strict unattended conditional sending (`unless_reply`) is not supported for {}: no bound observation source certifies strict negative absence",
                    f.app
                ));
            }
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
        let plan = Plan { at, unless_reply, thread, work, approved_by: None, hold: None, before_dispatch };
        let words = plan_words(&plan);
        let id = self.stage_item(&send, &run, &f, shown.as_ref(), StageMeta { kind, dests: &dests, reason: PLANNED, plan: Some(plan) }).await?;
        if unless_reply {
            let bound = self.read(|s| s.staged.get(&id).and_then(|item| self.build_reply_condition_bound(s, item, 0)));
            if let Some(cond) = bound {
                let _ =
                    self.emit("kernel", Ev::Staged(Change::ConditionBound { id: id.clone(), revision: 0, condition: Box::new(cond), deadline_at: conditional_deadline(at) })).await;
            }
        }
        Ok((
            format!("Planned {id}: it is held for the person to approve, and once they have it goes {words}. Nothing went out yet, and nothing else waits on it."),
            false,
            Some(json!({ "id": id, "at": at })),
        ))
    }

    /// Resolve an explicitly named open-work item for a planned send.
    /// Never guesses a target solely because one open item exists in the thread.
    fn plan_work(&self, run: &crate::state::Run, named: Option<&str>) -> Option<String> {
        let id = named.map(str::trim).filter(|i| !i.is_empty())?;
        self.read(|s| s.open_work.open_of(&run.person).find(|i| i.id == id).map(|i| i.id.clone()))
    }

    /// Whether every reply app for `(person, app, work)` has at least one bound
    /// active observation source certified for `Predicate::StrictNegativeAbsence`.
    fn strict_conditional_supported(&self, person: &str, app: &str, work: Option<&str>) -> bool {
        self.read(|s| {
            let apps = self.reply_apps_in(s, person, app, work);
            if apps.is_empty() {
                return false;
            }
            apps.iter().all(|target_app| {
                self.connectors_in(s).iter().any(|c| {
                    crate::open_work::same_app(Some(&c.name), target_app)
                        && self.connected(c, person)
                        && !self.lapsed(c, person)
                        && c.watch.iter().any(|w| {
                            w.observation.as_ref().is_some_and(|desc| {
                                crate::observation::effective_predicates(&desc.adapter_kind, &desc.supported_predicates, true)
                                    .contains(&crate::observation::Predicate::StrictNegativeAbsence)
                            })
                        })
                })
            })
        })
    }

    /// Whether one of the person's apps named `app` is watched by a poll.
    fn watched_app_in(&self, s: &crate::state::State, person: &str, app: &str) -> bool {
        self.cfg.proactive.on
            && self.connectors_in(s).iter().any(|c| crate::open_work::same_app(Some(&c.name), app) && self.connected(c, person) && c.watch.iter().any(|w| w.poll_minutes.is_some()))
    }

    /// The watched apps a reply that stops a plan comes in: its own app,
    /// and the one its open work waits in.
    pub(super) fn reply_apps(&self, person: &str, app: &str, work: Option<&str>) -> Vec<String> {
        self.read(|s| self.reply_apps_in(s, person, app, work))
    }

    /// Same as [`Self::reply_apps`] when the caller already holds a `State`
    /// read guard (avoids nested `Kernel::read`).
    pub(super) fn reply_apps_in(&self, s: &crate::state::State, person: &str, app: &str, work: Option<&str>) -> Vec<String> {
        let waits = work.and_then(|w| s.open_work.get(w).and_then(|i| i.waiting_app.clone()));
        let mut apps: Vec<String> = [Some(app.to_string()), waits].into_iter().flatten().filter(|a| self.watched_app_in(s, person, a)).collect();
        apps.dedup();
        apps
    }

    /// Send the approved plans whose time has come. Unconditional plans go on
    /// their existing path. Conditional (`unless_reply`) plans are evaluated
    /// through [`super::condition::evaluate`] against bound source observations
    /// and persist `Replied`, `Held`, or a checked one-use reservation.
    pub async fn send_planned(self: &Arc<Self>, now: DateTime<Utc>) {
        self.dispatch_grace_due(now).await;
        self.expire_due_peer_handoffs(now).await;
        let due = self.read(|s| s.staged.plans_due(now));
        for item in due {
            let Some(plan) = item.plan.clone() else { continue };
            let Some(by) = plan.approved_by.clone() else { continue };
            if plan.unless_reply {
                self.execute_conditional_plan(&item, &by, now).await;
                continue;
            }
            let Some(_one) = Claim::take(&item.id) else { continue };
            let still = self
                .read(|s| s.staged.get(&item.id).cloned())
                .filter(|i| i.resolution.is_none() && i.plan.as_ref().is_some_and(|p| p.approved_by.is_some() && p.hold.is_none() && !p.unless_reply));
            let Some(item) = still else { continue };
            let id = item.id.clone();
            let change = match Box::pin(self.send_staged_authorized(&item, &by, super::StagedAuth::OrdinaryApproved)).await {
                Ok(Sent::Done) => Change::Resolved { id, outcome: Resolution::Sent, by: by.clone(), grant_id: None },
                Ok(Sent::Changed(_)) => Change::Resolved { id, outcome: Resolution::Edited, by: "kernel".into(), grant_id: None },
                Ok(Sent::NotDone(why)) => {
                    tracing::warn!("planned send {id} did not go: {why}");
                    Change::Held { id, reason: "send_failed".into(), held_at: now, deadline_at: plan.at }
                }
                Err(e) => {
                    tracing::warn!("planned send {id} did not go: {e:#}");
                    Change::Held { id, reason: "send_failed".into(), held_at: now, deadline_at: plan.at }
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
    #[cfg(test)]
    pub(crate) async fn plans_replied(
        &self,
        person: &str,
        app: &str,
        news: &[(String, Value)],
        replied: &[(String, String)],
        before: Option<DateTime<Utc>>,
    ) -> Result<Vec<(String, String)>> {
        let Some(before) = before else { return Ok(vec![]) };
        let hits = self.read(|s| s.staged.matching_plan_hits(person, app, news, replied, before));
        let mut woke = vec![];
        for (id_s, work_opt, fresh) in hits {
            let now = Utc::now();
            let outcome = self
                .try_emit_all::<bool, ()>(|s| {
                    let Some(cur) = s.staged.get(&id_s) else {
                        return crate::kernel::CheckedPlan::Replay(false);
                    };
                    if cur.resolution.is_some() {
                        return crate::kernel::CheckedPlan::Replay(false);
                    }
                    let mut evs = Vec::new();
                    if let Some(resv) = cur.reservation.as_ref().filter(|r| !r.cancelled && !r.consumed) {
                        evs.push((
                            "kernel".into(),
                            Ev::Staged(Change::ReservationCancelled {
                                id: id_s.clone(),
                                reservation_id: resv.reservation_id.clone(),
                                reason: "qualifying_reply_received".into(),
                                at: now,
                            }),
                        ));
                    }
                    evs.push(("kernel".into(), Ev::Staged(Change::Resolved { id: id_s.clone(), outcome: Resolution::Replied, by: "kernel".into(), grant_id: None })));
                    crate::kernel::CheckedPlan::Emit(evs, true)
                })
                .await?;
            let stopped = matches!(outcome, crate::commit::WriteOutcome::Committed { receipt: true, .. });
            if stopped {
                if let Some(w) = work_opt {
                    woke.push((w, fresh));
                }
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

    /// The person approves an unedited plan under the checked writer: it goes
    /// at its time. A repeated identical approval replays the original receipt
    /// without appending another event or sending.
    pub(crate) async fn approve_plan_checked(&self, id: &str, by: &str) -> Result<crate::commit::WriteOutcome<Value, String>> {
        let id_owned = id.to_string();
        let by_owned = by.to_string();
        self.try_emit_all(|s| {
            let Some(item) = s.staged.get(&id_owned) else {
                return crate::kernel::CheckedPlan::Conflict(format!("unknown staged item {id_owned}"));
            };
            if item.resolution.is_some() {
                return crate::kernel::CheckedPlan::Conflict("staged item already resolved".into());
            }
            let Some(plan) = &item.plan else {
                return crate::kernel::CheckedPlan::Conflict(format!("{id_owned} is not a planned send"));
            };
            let receipt = plan_approval_receipt(&item.id, plan);
            if let Some(existing) = &plan.approved_by {
                if existing == &by_owned {
                    return crate::kernel::CheckedPlan::Replay(receipt);
                }
                return crate::kernel::CheckedPlan::Conflict("planned send already approved".into());
            }
            let next_rev = item.revision.saturating_add(1);
            let mut evs = vec![(by_owned.clone(), Ev::Staged(Change::Approved { id: item.id.clone(), by: by_owned.clone(), input: None, hash: None }))];
            if plan.unless_reply {
                if let Some(cond) = self.build_reply_condition_bound(s, item, next_rev) {
                    evs.push((
                        "kernel".into(),
                        Ev::Staged(Change::ConditionBound { id: item.id.clone(), revision: next_rev, condition: Box::new(cond), deadline_at: conditional_deadline(plan.at) }),
                    ));
                }
            }
            crate::kernel::CheckedPlan::Emit(evs, receipt)
        })
        .await
    }
}

pub(crate) fn plan_approval_receipt(id: &str, plan: &Plan) -> Value {
    let mut receipt = json!({ "id": id, "outcome": Value::Null, "approved": true, "at": plan.at, "sent": false, "executed": false });
    if let Some(hold) = &plan.hold {
        receipt["hold"] = json!(hold);
    }
    receipt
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
            revision: 0,
            condition: None,
            condition_deadline: None,
            reservation: None,
            dispatch_attempt: None,
            commands: Default::default(),
        }
    }

    fn plan(at: DateTime<Utc>) -> Plan {
        Plan { at, unless_reply: true, thread: Some("18c2".into()), work: Some("work_1".into()), approved_by: None, hold: None, before_dispatch: false }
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
    fn held_conditional_plan_suspends_release_without_becoming_plain_send_and_keeps_historical_unplanned_replay() {
        let mut l = Ledger::default();
        let at = Utc::now() - Duration::hours(2);
        let deadline = conditional_deadline(at);
        let now = Utc::now();
        l.apply(&Change::Created(Box::new(item("st_cond", Some(plan(at))))));
        l.apply(&Change::Approved { id: "st_cond".into(), by: "person:sam".into(), input: None, hash: None });
        assert_eq!(l.plans_due(now).len(), 1);
        l.apply(&Change::Held { id: "st_cond".into(), reason: "unsupported_predicate".into(), held_at: now, deadline_at: deadline });
        let held = l.get("st_cond").unwrap();
        let p = held.plan.as_ref().expect("conditional hold must keep the plan intact");
        assert_eq!(p.hold.as_ref().map(|h| h.reason.as_str()), Some("unsupported_predicate"));
        assert_eq!(p.hold.as_ref().map(|h| h.deadline_at), Some(deadline));
        assert!(l.plans_due(now).is_empty(), "held conditional plan must not re-enter automatic release");
        assert_eq!(l.stoppable("sam", now).len(), 1, "held conditional plan must remain cancellable by a late reply");

        // Historical Change::Unplanned events still decode and replay cleanly.
        l.apply(&Change::Created(Box::new(item("st_legacy", Some(plan(at))))));
        l.apply(&Change::Approved { id: "st_legacy".into(), by: "person:sam".into(), input: Some(json!({ "to": "emely@example.com" })), hash: Some("h2".into()) });
        let i = l.get("st_legacy").unwrap();
        assert_eq!(i.input["to"], "emely@example.com");
        assert_eq!(i.hash.as_deref(), Some("h2"));
        l.apply(&Change::Unplanned { id: "st_legacy".into() });
        assert!(l.get("st_legacy").unwrap().plan.is_none());
        assert_eq!(l.open_for("sam").len(), 2);
    }

    #[test]
    fn a_plans_words_say_when_and_what_stops_it() {
        let at = DateTime::parse_from_rfc3339("2026-12-04T09:00:00Z").unwrap().to_utc();
        assert_eq!(plan_words(&plan(at)), "at 2026-12-04T09:00:00Z, unless a reply comes first");
        assert_eq!(plan_words(&Plan { unless_reply: false, ..plan(at) }), "at 2026-12-04T09:00:00Z");
    }
}
