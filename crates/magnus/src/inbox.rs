//! The inbox: every human decision (U1). Items reach people through this API
//! only, outside the agent's context (B5); the agent sees only that it waits.

use crate::config::Person;
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::start::{Given, Origin, Start};
use crate::state::{Item, State, Status};
use crate::tools::Label;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;

pub enum Answer {
    Ok,
    /// Decided, and the decision started this task: an idea the person
    /// started, so the app can open it (it has no conversation).
    Started(String),
    Forbidden(&'static str),
    NotFound,
    Conflict(&'static str),
    Invalid(String),
}

pub fn may_respond(_s: &State, p: &Person, i: &Item) -> bool {
    match i.kind.as_str() {
        // An ask goes to the requester and its card shows only to them
        // (spec rev 145, Approvals): never to the server's owner or an
        // approver role, whose work it is not.
        "approval" => i.person == p.id,
        // Setting policy is separate from approving (E7).
        "policy_proposal" => crate::people::rights(p).may_write_policy_layer(i.details["layer"].as_str().unwrap_or_default()),
        crate::consent::APP_TOOLS => crate::people::rights(p).decides_app_tools(),
        "deletion_request" => crate::people::rights(p).decides_deletion_requests(),
        // A message shared with someone is theirs alone, the owner's too.
        "shared" => i.person == p.id,
        // Only someone with the role who may read the entry makes it a company fact.
        "endorsement" => {
            crate::knowledge::may_endorse(p)
                && crate::knowledge::can_read(p, &serde_json::from_value::<Vec<Vec<String>>>(i.details["readers"].clone()).unwrap_or_else(|_| vec![vec![]]))
        }
        // A task's questions, reviews and notices are its person's alone.
        _ => i.person == p.id,
    }
}

pub fn visible(s: &State, p: &Person, i: &Item) -> bool {
    i.person == p.id || may_respond(s, p, i)
}

/// What an approval's risk means for the person deciding (U6): the
/// consequence of a destructive action is stated on the card, never left to
/// the details.
pub(crate) fn consequence(i: &Item) -> Option<&'static str> {
    if i.kind != "approval" {
        return None;
    }
    match i.details["risk"].as_str().unwrap_or_default() {
        "irreversible" => Some("This cannot be undone once it runs."),
        "financial" => Some("This spends or moves money and cannot be undone."),
        "reversible_write" => Some("This changes data outside the server. It can be undone afterwards."),
        _ => None,
    }
}

/// An item blocks when a run is paused waiting on it; the app interrupts
/// only for those and batches the rest (U3).
pub fn blocking(s: &State, i: &Item) -> bool {
    i.resolution.is_none() && i.run.as_ref().and_then(|r| s.runs.get(r)).is_some_and(|r| r.status == Status::Suspended && r.waiting_item.as_deref() == Some(&i.id))
}

/// Whether the card's run is stopped waiting on it: the card it stopped on
/// or, for a stop that names no card (a sign-in, a takeover asked for, a
/// held reply met again), a card of the kind it stopped for. Only then
/// does an answer to it let the run go on (a card answers the wait it was
/// made for, decisions/2026-11-23-a-card-answers-its-own-wait.md).
pub(crate) fn waits_on(s: &State, i: &Item) -> bool {
    i.run.as_ref().and_then(|r| s.runs.get(r)).is_some_and(|r| {
        r.status == Status::Suspended
            && match r.waiting_item.as_deref() {
                Some(w) => w == i.id,
                None => r.reason.as_deref() == Some(i.kind.as_str()),
            }
    })
}

/// Whether the card's run has ended.
fn run_ended(s: &State, i: &Item) -> bool {
    i.run.as_ref().and_then(|r| s.runs.get(r)).is_some_and(|r| r.status.terminal())
}

/// An item's kind as it is answered and shown now. A task or schedule
/// proposal from before rev 140 is a suggestion: one accept starts it.
pub(crate) fn inbox_kind(kind: &str) -> &str {
    match kind {
        "task_proposal" | "schedule_proposal" => "suggestion",
        k => k,
    }
}

pub fn render(s: &State, p: &Person, i: &Item) -> Value {
    let tier = match inbox_kind(&i.kind) {
        "approval" => i.details["risk"].as_str().unwrap_or("unknown").to_string(),
        k => k.to_string(),
    };
    // The conversation its task came from, for the person whose it is: the
    // same card shows there as in the inbox.
    let thread = i.task.as_ref().and_then(|t| s.tasks.get(t)).filter(|t| t.person == p.id).and_then(|t| t.chat.as_ref()).map(|c| c.thread.clone());
    json!({
        "id": i.id,
        "kind": inbox_kind(&i.kind),
        "task_id": i.task,
        "thread": thread,
        "run_id": i.run,
        "person": i.person,
        "summary": i.summary,
        // What the card is made from; its reasoning (rule, policy, taint,
        // the reviewer's words) is for the developer view alone.
        "details": if i.kind == "approval" { crate::asks::without_reasoning(&i.details) } else { i.details.clone() },
        "ask": (i.kind == "approval").then(|| crate::asks::card(s, p, i)),
        "created_at": i.created_at,
        "opened_at": s.inbox.items_opened().get(&i.id),
        "status": if i.resolution.is_some() { "resolved" } else { "open" },
        "resolution": i.resolution.as_ref().map(|(d, s, t, by)| json!({ "decision": d, "scope": s, "text": t, "by": by })),
        "can_respond": i.resolution.is_none() && may_respond(s, p, i),
        "blocking": blocking(s, i),
        "tier": tier,
        "consequence": consequence(i),
    })
}

impl Kernel {
    /// Store a human-edited tool call payload approved via edit-before-approving.
    pub(crate) fn record_approved_edit(&self, run: &str, call_id: &str, input: Value) {
        if let Ok(mut m) = self.approved_edits.lock() {
            m.insert((run.to_string(), call_id.to_string()), input);
        }
    }

    /// Take any human-edited payload recorded for `(run, call_id)` before dispatch.
    pub(crate) fn take_approved_edit(&self, run: &str, call_id: &str) -> Option<Value> {
        self.approved_edits.lock().ok().and_then(|mut m| m.remove(&(run.to_string(), call_id.to_string())))
    }

    pub async fn respond(self: &Arc<Self>, p: &Person, item_id: &str, body: &Value) -> Result<Answer> {
        let Some(owner) = self.read(|s| s.inbox.items().get(item_id).map(|i| i.person.clone())) else {
            return Ok(Answer::NotFound);
        };
        let decide = self.decide.lock(&format!("person:{owner}")).await;
        let Some(item) = self.read(|s| s.inbox.items().get(item_id).cloned()) else { return Ok(Answer::NotFound) };
        if !self.read(|s| visible(s, p, &item)) {
            return Ok(Answer::NotFound);
        }
        if !self.read(|s| may_respond(s, p, &item)) {
            return Ok(Answer::Forbidden("you do not hold the role this decision needs"));
        }
        // A card its run waited on is closed when the run ends (the fold);
        // one made after the end is refused the same.
        let ended = self.read(|s| run_ended(s, &item)) && crate::state::inbox::WAITS_OF_A_RUN.contains(&item.kind.as_str());
        if ended || item.resolution.as_ref().is_some_and(|r| r.2.as_deref() == Some(crate::state::inbox::RUN_ENDED_TEXT)) {
            return Ok(Answer::Conflict("the task this was for has ended"));
        }
        if item.resolution.is_some() {
            return Ok(Answer::Conflict("already decided"));
        }
        let decision = body["decision"].as_str().unwrap_or_default().to_string();
        // An outside agent's request, or the reply to one (`a2a::reply`).
        if matches!(item.kind.as_str(), crate::a2a::REQUEST_ITEM | crate::a2a::REPLY_ITEM) {
            return self.outside_respond(p, &item, &decision).await;
        }
        if item.kind == crate::shared::ask_peer::PEER_ASK_ITEM {
            return self.peer_ask_respond(p, &item, &decision).await;
        }
        // Masked as it arrives: an answer, a reason or a note may hold a
        // secret the person typed (spec, Typed secrets).
        let typed = body["text"].as_str().map(crate::typed_secrets::Typed::new);
        let text: Option<String> = typed.map(String::from);
        let actor = format!("person:{}", p.id);
        let run = item.run.clone().unwrap_or_default();
        let call_id = item.details["call_id"].as_str().unwrap_or_default().to_string();
        let resolve = |scope: Option<String>| Ev::ItemResolved { id: item.id.clone(), decision: decision.clone(), scope, text: text.clone() };
        // The decision and everything it causes go to the log in one write
        // (#194): a crash leaves all of it or none, never a decided card
        // whose grant, result or resumption is missing.
        let start: Vec<(String, Ev)>;
        let mut evs: Vec<(&str, Ev)> = Vec::new();
        // The run ends with this decision: its resources go once it is written.
        let mut ended = false;
        // The run is cancelled with this decision, its sub-agents with it.
        let mut ends_run = false;
        // A task an approval started is driven from now: its run, and the task.
        let mut started: Option<String> = None;
        let mut started_task: Option<String> = None;
        // An app its card disconnects is removed once the decision is written.
        let mut removed: Option<String> = None;
        let mut pending_approved_edit: Option<(String, String, Value)> = None;
        let mut pending_edit_obs: Option<(String, String, String, String, Value, Value)> = None;

        match (inbox_kind(&item.kind), decision.as_str()) {
            ("approval", "approve") => {
                use crate::asks::Reason;
                // Allow ("task") covers the rest of the task for the same kind
                // and destinations; Allow always saves a narrow rule as well;
                // "once" is Allow where only this action may be allowed.
                let scope = body["scope"].as_str().unwrap_or("once").to_string();
                if !["once", "task", "always"].contains(&scope.as_str()) {
                    return Ok(Answer::Invalid(format!("unknown scope {scope}")));
                }
                let rule = item.details["rule"].as_str().map(String::from);
                let reason = Reason::of(rule.as_deref());
                if scope != "once" && !reason.is_some_and(Reason::task_wide) {
                    return Ok(Answer::Invalid("this can only be allowed one action at a time: a payment, or private data going to a new destination".into()));
                }
                if scope != "once" && crate::asks::one_action_only(&item.details) {
                    return Ok(Answer::Invalid("this can only be allowed one action at a time: an action on the person's computer after the work read outside content".into()));
                }
                let tool = item.details["tool"].as_str().unwrap_or_default().to_string();
                let app = item.details["app"].as_str().unwrap_or_default().to_string();
                // Optional human edit-before-approving: merge edited fields onto the
                // pending tool call input, recompute input_hash, and store for dispatch.
                let (input_hash, dests, edited_keys) = if let Some(patch) = body.get("edited_input").filter(|v| !v.is_null()) {
                    let Some(patch_obj) = patch.as_object() else {
                        return Ok(Answer::Invalid("edited_input must be a JSON object".into()));
                    };
                    let before = item.details.get("input").cloned().unwrap_or_else(|| json!({}));
                    let mut merged = before.clone();
                    let keys: Vec<String> = patch_obj.keys().cloned().collect();
                    if let Some(base) = merged.as_object_mut() {
                        for (k, v) in patch_obj {
                            base.insert(k.clone(), v.clone());
                        }
                    } else {
                        merged = Value::Object(patch_obj.clone());
                    }
                    let new_hash = crate::boundary::input_hash(&tool, &merged);
                    let mut new_dests = crate::asks::item_destinations(&item.details);
                    for a in crate::tools::addresses_in(&merged.to_string()) {
                        if !new_dests.contains(&a) {
                            new_dests.push(a);
                        }
                    }
                    if p.id == item.person {
                        pending_edit_obs = Some((item.person.clone(), run.clone(), item.id.clone(), item.summary.clone(), before, merged.clone()));
                    }
                    pending_approved_edit = Some((run.clone(), call_id.clone(), merged));
                    (Some(new_hash), new_dests, keys)
                } else {
                    (item.details["input_hash"].as_str().map(String::from), crate::asks::item_destinations(&item.details), Vec::new())
                };
                if scope == "always" {
                    if body.get("edited_input").is_some_and(|v| !v.is_null()) {
                        return Ok(Answer::Invalid("edited actions can only be allowed once".into()));
                    }
                    if !crate::asks::always_offered(rule.as_deref()) || p.id != item.person || app.is_empty() {
                        return Ok(Answer::Invalid("Allow always is not offered for this".into()));
                    }
                    let risk_str = item.details["risk"].as_str().unwrap_or_default();
                    let (compiled, words) = match body["pattern_id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(pid) => {
                            let Some(prop) = crate::rule_patterns::propose_for_ask(&app, &tool, risk_str, &dests, true).into_iter().find(|pr| pr.id == pid) else {
                                return Ok(Answer::Invalid(format!("unknown or disallowed rule pattern {pid}")));
                            };
                            let compiled = match crate::rules::compile(&item.person, &app, &prop.tool, &prop.destinations, false, crate::rules::Effect::Allow) {
                                Ok(c) => c,
                                Err(e) => return Ok(Answer::Invalid(e)),
                            };
                            (compiled, prop.summary)
                        }
                        None => {
                            let compiled = match crate::asks::always_rule(&item.person, &app, &tool, &dests) {
                                Ok(c) => c,
                                Err(e) => return Ok(Answer::Invalid(e)),
                            };
                            (compiled, format!("Always allow: {}", item.summary))
                        }
                    };
                    let rule_id = new_id("rule");
                    evs.push((&actor, Ev::Rule(crate::rules::Change::Proposed { id: rule_id.clone(), person: item.person.clone(), compiled: Some(compiled), words: Some(words) })));
                    evs.push((&actor, Ev::Rule(crate::rules::Change::Accepted { id: rule_id })));
                }
                evs.push((&actor, resolve(Some(scope.clone()))));
                evs.push((
                    &actor,
                    Ev::Approval(crate::events::ApprovalPayload {
                        id: new_id("appr"),
                        item: item.id.clone(),
                        person: item.person.clone(),
                        task: item.task.clone().unwrap_or_default(),
                        tool,
                        input_hash,
                        scope: if scope == "always" { "once".into() } else { scope },
                        until: None,
                        reason: rule,
                        risk: item.details["risk"].as_str().map(String::from),
                        destinations: Some(dests),
                    }),
                ));
                let (answered, step) = self.read(|st| st.runs.get(&run).map_or((false, 0), |r| (r.results.contains_key(&call_id), r.replies.len() as u32)));
                if !edited_keys.is_empty() {
                    let said = format!("The person edited {} before allowing this action; the edited payload will run.", edited_keys.join(", "));
                    evs.push(("kernel", Ev::Notice { run: run.clone(), step, text: said }));
                }
                // Unwatched work went on without this (`unattended.rs`): it is told.
                if answered {
                    let said = format!("The person allowed what waited for them: {} Do it now if it is still needed.", item.summary);
                    evs.push(("kernel", Ev::Notice { run: run.clone(), step, text: said }));
                }
                evs.extend(self.resume_on(&run, &item));
            }
            // What the monitor held goes on, or is refused when the run asks again.
            ("monitor", "allow" | "reject") => {
                evs.push((&actor, resolve(None)));
                evs.extend(self.resume_on(&run, &item));
            }
            // They would rather not sign in: the agent is told and goes on.
            ("secure_form", "decline") => {
                let steps = self.read(|st| st.runs.get(&run).map_or(0, |r| r.replies.len() as u32));
                evs.push((&actor, resolve(None)));
                evs.push((
                    "kernel",
                    Ev::Notice { run: run.clone(), step: steps, text: "The person chose not to sign in, so that site is not available to you for this task.".to_string() },
                ));
                evs.extend(self.resume_on(&run, &item));
            }
            // Asked to take over: done some other way, or not at all.
            ("takeover_request", "done" | "decline") => {
                let steps = self.read(|st| st.runs.get(&run).map_or(0, |r| r.replies.len() as u32));
                let said = if decision == "done" {
                    "The person says they did that step themselves. The screen may have changed since your last screenshot."
                } else {
                    "The person chose not to take over, so that step will not be done for this task."
                };
                evs.push((&actor, resolve(None)));
                evs.push(("kernel", Ev::Notice { run: run.clone(), step: steps, text: said.to_string() }));
                evs.extend(self.resume_on(&run, &item));
                let clear_evs: Vec<Ev> =
                    self.read(|s| s.open_work.open_of(&item.person).filter_map(|w| Kernel::clear_work_blocker_event(s, &item.person, &w.id, &item.id).map(|(_, ev)| ev)).collect());
                for clear_ev in clear_evs {
                    evs.push(("kernel", clear_ev));
                }
            }
            // Don't allow: that action stops, and the agent carries on with
            // what does not depend on it.
            ("approval", "reject") => {
                evs.push((&actor, resolve(None)));
                evs.extend(reply(&run, &call_id, crate::asks::declined(text.as_deref()), true, Label::PRINCIPAL));
                evs.extend(self.resume_on(&run, &item));
            }
            ("review", "accept") => {
                evs.push((&actor, resolve(None)));
                for c in item.details["criteria"].as_array().cloned().unwrap_or_default() {
                    evs.push((
                        &actor,
                        Ev::Verification(crate::events::VerificationPayload {
                            run: run.clone(),
                            criterion: c["id"].as_str().unwrap_or_default().into(),
                            passed: true,
                            evidence: json!({ "reviewed_by": p.id, "note": text }),
                            by: actor.clone(),
                        }),
                    ));
                }
                evs.extend(reply(&run, &call_id, "The person reviewed the work and accepted it.", false, Label::PRINCIPAL));
                evs.push((
                    &actor,
                    Ev::Completed {
                        run: run.clone(),
                        summary: item.details["summary"].as_str().unwrap_or_default().into(),
                        view: item.details.get("view").filter(|v| !v.is_null()).cloned(),
                        spoken: item.details["spoken"].as_str().map(String::from),
                    },
                ));
                ended = true;
            }
            ("review", "reject") => {
                evs.push((&actor, resolve(None)));
                let msg = format!(
                    "The person reviewed the work and did not accept it{}. The task stays open; a retry without changes will not help.",
                    text.as_ref().map(|t| format!(": {t}")).unwrap_or_default()
                );
                evs.extend(reply(&run, &call_id, msg, true, Label::PRINCIPAL));
                evs.extend(self.resume_on(&run, &item));
            }
            // A contract change asked before contracts were retired (rev
            // 147): whatever the answer, the run goes on without one.
            ("contract_change", _) => {
                evs.push((&actor, resolve(None)));
                evs.extend(reply(&run, &call_id, "Historical contract change closed.", true, Label::PRINCIPAL));
                evs.extend(self.resume_on(&run, &item));
            }
            ("question", "answer") => {
                evs.push((&actor, resolve(None)));
                let answer_text = format!("The person answered: {}", text.clone().unwrap_or_default());
                let non_blocking = item.details["non_blocking"].as_bool().unwrap_or(false);
                if non_blocking {
                    if !run.is_empty() {
                        let step = self.read(|s| s.runs.get(&run).map_or(0, |r| r.replies.len() as u32));
                        evs.push(("kernel", Ev::Notice { run: run.clone(), step, text: format!("Answer to question {}: {answer_text}", item.id) }));
                    }
                } else {
                    evs.extend(reply(&run, &call_id, answer_text, false, Label::PRINCIPAL));
                    evs.extend(self.resume_on(&run, &item));
                }
                if let Some(work_id) = item.details["work_id"].as_str().filter(|s| !s.is_empty()) {
                    if let Some((_, clear_ev)) = self.read(|s| Kernel::clear_work_blocker_event(s, &item.person, work_id, &item.id)) {
                        evs.push(("kernel", clear_ev));
                    }
                }
            }
            ("policy_proposal", "accept") => {
                let layer = item.details["layer"].as_str().unwrap_or_default().to_string();
                let add = item.details["cedar"].as_str().unwrap_or_default();
                // Accepting cannot loosen what a layer above holds.
                if let Err(why) = crate::policy::layers::tightens_only(&layer, add) {
                    return Ok(Answer::Invalid(why));
                }
                let current =
                    self.read(|s| s.org.policies().get(&layer).cloned()).unwrap_or_else(|| if layer == "org" { crate::policy::DEFAULT_ORG.to_string() } else { String::new() });
                let next = format!("{current}\n{add}\n");
                if let Err(e) = crate::policy::validate(&next) {
                    return Ok(Answer::Invalid(format!("the combined policy does not parse: {e}")));
                }
                evs.push((&actor, resolve(None)));
                evs.push((&actor, Ev::PolicySet { layer, cedar: next }));
            }
            // A suggestion of a schedule starts with the suggesting run's
            // taint, as a chat card's does; each run takes the server's
            // per-task budget when it fires (spec rev 133). Accepting it is
            // all it needs (spec rev 140).
            ("suggestion", "accept") if crate::suggestions::timed(&item.details) => {
                let from = self.read(|s| item.run.as_ref().and_then(|r| s.runs.get(r)).map(|r| Label { untrusted: r.untrusted, private: r.private }));
                let text = item.details["text"].as_str().unwrap_or_default().to_string();
                let title = item.details["title"].as_str().map(String::from);
                let system = crate::outcomes::is_heartbeat_text(title.as_deref(), &text);
                evs.push((&actor, resolve(None)));
                evs.push((
                    &actor,
                    Ev::ScheduleSet {
                        id: new_id("sched"),
                        person: item.person.clone(),
                        text,
                        every_minutes: item.details["every_minutes"].as_u64().map(|m| m as u32),
                        daily_at: item.details["daily_at"].as_str().map(String::from),
                        budget: None,
                        card: None,
                        label: from,
                        title,
                        until: serde_json::from_value(item.details["until"].clone()).ok().flatten(),
                        max_runs: item.details["max_runs"].as_u64().map(|m| m as u32),
                        scope: item.details["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from),
                        // Accepted from the inbox, outside a conversation: no chat thread.
                        thread: None,
                        quarantine_schema: None,
                        system,
                    },
                ));
            }
            // A task a task or a review suggested starts as a chat card's
            // does: the server's per-task budget, the card's scope and
            // title, the suggesting run's model and taint, and it starts now
            // (#393).
            ("suggestion", "accept") => {
                let from = self.read(|s| {
                    item.run.as_ref().and_then(|r| s.runs.get(r)).map(|r| (r.config.adapter.clone(), r.config.model.clone(), Label { untrusted: r.untrusted, private: r.private }))
                });
                let given = Given {
                    model: from.as_ref().map(|f| (f.0.clone(), f.1.clone())),
                    label: from.map(|f| f.2),
                    title: item.details["title"].as_str().map(String::from),
                    scope: item.details["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from),
                    ..Default::default()
                };
                let text = item.details["text"].as_str().unwrap_or_default();
                // Admitted as any start is: a switch or a pause, the person's
                // models and the month's limit.
                let ready = match self.admit(Start::new(&item.person, text, Origin::Request { by: p.id.clone() }).given(given)).await {
                    Ok(r) => r,
                    Err(e) if e.is::<crate::kernel::KillSwitchOn>() => return Ok(Answer::Conflict("the kill switch is engaged")),
                    Err(e) if crate::halts::is_refusal(&e) => return Ok(Answer::Conflict("a kill switch or a pause holds this person's agent")),
                    Err(e) => return Ok(Answer::Invalid(e.to_string())),
                };
                evs.push((&actor, resolve(None)));
                started = Some(ready.run.clone());
                started_task = Some(ready.task.clone());
                start = ready.events();
                evs.extend(start.iter().map(|(by, e)| (by.as_str(), e.clone())));
            }
            // An entry becomes a company fact; its source stays attached, and
            // who endorsed it, from which card, is in the log.
            ("endorsement", "endorse") => {
                let entry = item.details["entry"].as_str().unwrap_or_default().to_string();
                if self.read(|s| s.library.knowledge().get(&entry).map(|e| e.integrity.clone())).is_none() {
                    return Ok(Answer::Invalid("the entry no longer exists".into()));
                }
                evs.push((&actor, resolve(None)));
                evs.push((&actor, Ev::KnowledgeEndorsed { id: entry.clone(), by: p.id.clone(), item: Some(item.id.clone()), note: text.clone() }));
            }
            // The owner of a chat shared on its own lets one more person in.
            (crate::shared::chat_share::RESHARE, "approve") => match self.read(|s| crate::shared::chat_share::approved(s, &p.id, &item.details)) {
                Ok(ev) => {
                    evs.push((&actor, resolve(None)));
                    evs.push((&actor, ev));
                }
                Err(why) => return Ok(Answer::Invalid(why.into())),
            },
            (crate::shared::chat_share::RESHARE, "decline") => {
                evs.push((&actor, resolve(None)));
            }
            ("endorsement", "decline") => {
                evs.push((&actor, resolve(None)));
            }
            // The owner says what became of a request to delete someone's
            // data; the note tells the person.
            ("deletion_request", "done") | ("deletion_request", "decline") => {
                evs.push((&actor, resolve(None)));
            }
            ("suggestion", "reject" | "decline" | "dismiss")
            | ("policy_proposal", "reject")
            | ("message", "dismiss")
            | ("shared", "dismiss")
            | ("observation", "dismiss")
            | ("interrupt", "dismiss") => {
                evs.push((&actor, resolve(None)));
            }
            // The notice a run stopped on, put away: the person does not want
            // it to go on, so it ends. Left paused on no card, it held its
            // chat from the trash for good. The kill switch's and a
            // schedule's notices stand for no such stop.
            ("notice", "dismiss") => {
                evs.push((&actor, resolve(None)));
                let reason = item.details["reason"].as_str().unwrap_or_default();
                ends_run = !reason.is_empty() && !reason.starts_with("schedule_") && !crate::halts::is_kill(reason) && self.read(|s| waits_on(s, &item));
            }
            // Only the kernel's own notices (which name a reason) can continue a
            // run; a message the agent wrote cannot.
            // A schedule's own notices (paused, ended) stand for no run to go
            // on: the schedule's Resume does that, and nothing ends twice.
            ("notice", "extend") | ("notice", "resume")
                if item.details["reason"].is_string()
                    && !item.details["reason"].as_str().unwrap_or_default().starts_with("schedule_")
                    && item.run.is_some()
                    && (decision != "extend" || item.details["reason"] == "budget") =>
            {
                // The kill switch's notice is the person's own Continue for
                // the run it stopped, as the task's Resume is (K53: nothing
                // else resumes it), and never while the switch is on again.
                let stopped = item.details["reason"].as_str().is_some_and(crate::halts::is_kill)
                    && self.read(|s| s.runs.get(&run).is_some_and(|r| r.status == Status::Suspended && r.reason.as_deref().is_some_and(crate::halts::is_kill)));
                if stopped && self.halt_of(&run, None).is_some() {
                    return Ok(Answer::Conflict("the kill switch is engaged"));
                }
                // More budget is for the stop this notice is about: a run
                // resumed since (its task's Resume) or ended gets none from it.
                if !stopped && decision == "extend" && !self.read(|s| waits_on(s, &item)) {
                    return Ok(Answer::Conflict("the task is no longer stopped on this notice"));
                }
                evs.push((&actor, resolve(None)));
                if stopped {
                    evs.push((&actor, Ev::Resumed { run: run.clone() }));
                } else {
                    if decision == "extend" {
                        if let Some(mut b) = self.read(|s| s.runs.get(&run).map(|r| r.config.budget.clone())) {
                            b.max_model_calls *= 2;
                            b.max_actions *= 2;
                            b.max_usd *= 2.0;
                            evs.push((&actor, Ev::BudgetExtended { run: run.clone(), budget: b }));
                        }
                    }
                    evs.extend(self.resume_on(&run, &item));
                }
            }
            // A third-party server's new tools that change or send: kept
            // under the app's connect consent, or the app removed (spec rev 140).
            (crate::consent::APP_TOOLS, "keep") => {
                evs.push((&actor, resolve(None)));
                evs.extend(crate::consent::kept(&item).into_iter().map(|e| (actor.as_str(), e)));
            }
            (crate::consent::APP_TOOLS, "disconnect") => {
                evs.push((&actor, resolve(None)));
                removed = item.details["app"].as_str().map(String::from);
            }
            ("workflow_gate", "allow" | "approve") => {
                let step_id = item.details["step_id"].as_str().unwrap_or_default().to_string();
                evs.push((&actor, resolve(None)));
                evs.push((
                    &actor,
                    Ev::Workflow(crate::workflow::Change::StepCompleted {
                        run: run.clone(),
                        step_id,
                        output: json!({ "approved": true, "by": p.id, "note": text }),
                        skipped: false,
                        duration_ms: 0,
                        llm_used: false,
                    }),
                ));
                evs.extend(self.resume_on(&run, &item));
            }
            ("workflow_gate", "reject") => {
                let reason = format!("workflow gate rejected{}", text.as_ref().map(|t| format!(": {t}")).unwrap_or_default());
                evs.push((&actor, resolve(None)));
                evs.push(("kernel", Ev::Workflow(crate::workflow::Change::RunFailed { run: run.clone(), error: reason.clone() })));
                evs.push((&actor, Ev::Failed { run: run.clone(), reason, by: actor.clone() }));
                for (_, sev) in self.read(|s| crate::run::disposition::build_atomic_settlement_events(s, &run, false)) {
                    evs.push(("kernel", sev));
                }
                ended = true;
            }
            (kind, d) => return Ok(Answer::Invalid(format!("{d:?} is not a decision for a {kind} item"))),
        }
        // Once the person sets up or dismisses the last open suggestion from an
        // Explore ideas run, dismiss that run's "ideas" notice so it disappears.
        if inbox_kind(&item.kind) == "suggestion" {
            let stale_notices: Vec<String> = self.read(|s| {
                s.inbox
                    .items()
                    .values()
                    .filter(|n| n.person == item.person && n.resolution.is_none() && n.kind == "notice" && n.details["reason"] == crate::openers::IDEAS)
                    .filter(|n| {
                        let notice_run = n.details["run"].as_str();
                        !s.inbox.items().values().any(|other| {
                            other.id != item.id
                                && other.person == item.person
                                && other.resolution.is_none()
                                && inbox_kind(&other.kind) == "suggestion"
                                && (notice_run.is_none() || other.run.as_deref() == notice_run)
                        })
                    })
                    .map(|n| n.id.clone())
                    .collect()
            });
            for nid in stale_notices {
                evs.push(("kernel", Ev::ItemResolved { id: nid, decision: "dismiss".into(), scope: None, text: None }));
            }
        }
        // A run resumed here is driven from now. One whose driver a crash
        // stopped is running in the log, and the kernel's sweep drives it.
        let resumed = evs.iter().any(|(_, e)| matches!(e, Ev::Resumed { .. }));
        if let Some((r, cid, merged)) = pending_approved_edit {
            self.record_approved_edit(&r, &cid, merged);
        }
        let cancelled_runs = if ends_run {
            evs.push((&actor, Ev::Cancelled { run: run.clone(), source: Some("button".into()), turn: None }));
            Some(self.cancel_tree_commit(&run, evs).await?)
        } else {
            self.emit_all(evs).await?;
            None
        };
        drop(decide);
        if let Some(runs) = cancelled_runs {
            self.stop_cancelled(runs).await;
        }
        if let Some((person, run_id, id, summary, before, after)) = pending_edit_obs {
            self.observe_edit(&person, &run_id, &id, &summary, &before, &after).await;
        }
        if resumed {
            self.wake(&run);
        }
        if let Some(id) = started {
            self.wake(&id);
        }
        if ended {
            self.on_stop(&run, true).await;
        }
        if let Some(app) = removed {
            if let Err((_, why)) = self.remove_connector(&actor, &app).await {
                tracing::warn!("disconnect {app} from its card: {why}");
            }
        }
        Ok(started_task.map_or(Answer::Ok, Answer::Started))
    }

    /// A card's answer lets its run go on only while the run waits on that
    /// card (`waits_on`): a run that went on since, and now waits on
    /// something else (a timer, another card), stays where it is.
    pub(crate) fn resume_on(&self, run: &str, item: &Item) -> Option<(&'static str, Ev)> {
        if !self.read(|s| waits_on(s, item)) {
            return None;
        }
        self.resume(run)
    }

    /// A suspended run goes on whatever it waits on, unless the kill switch
    /// holds it: for a resume that is no card's answer (a handback, a
    /// retired card). A card's answer goes through `resume_on`.
    pub(crate) fn resume(&self, run: &str) -> Option<(&'static str, Ev)> {
        if run.is_empty() {
            return None;
        }
        let (suspended, reason) = self.read(|s| s.runs.get(run).map(|r| (r.status == Status::Suspended, r.reason.clone()))).unwrap_or((false, None));
        (suspended && !reason.as_deref().is_some_and(crate::halts::is_kill) && self.halt_of(run, None).is_none()).then(|| ("kernel", Ev::Resumed { run: run.into() }))
    }
}

/// What the tool call waiting on the card is told of the decision.
pub(crate) fn reply(run: &str, call_id: &str, text: impl Into<String>, is_error: bool, label: Label) -> Option<(&'static str, Ev)> {
    if run.is_empty() || call_id.is_empty() {
        return None;
    }
    Some((
        "kernel",
        Ev::ToolResult {
            run: run.into(),
            call_id: call_id.into(),
            key: None,
            status: if is_error { "failed".into() } else { "done".into() },
            text: text.into(),
            is_error,
            label,
            data: None,
            sources: vec![],
            check: false,
        },
    ))
}
