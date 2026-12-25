//! Suggestions and the suggestion ledger (spec rev 140, Permissions and
//! tasks; #253).
//!
//! `suggest` is Magnus's own idea of work it could do for the person, once
//! (a task) or regularly (a schedule): a one-line goal, the evidence that it
//! would help, and what it would read, change or send. From a chat turn it
//! is a card in the thread; from a task, a review or an opener, which have
//! no thread, it is a `suggestion` item, shown in the For you section of
//! the person's Explore page (#393; 2026-11-21-ideas-go-to-explore). The
//! welcome's are such items too, also shown as its cards (`onboarding`). The person accepts it
//! with one action, and accepting grants the work it describes; they may
//! also put it off ("Not now") or decline it with a reason. The evidence
//! must point at something real, a tool result the run read or a task of
//! the person's, or the card is refused.
//!
//! A request in chat needs no card: `create_task` and `create_schedule` set
//! the work up at once. Cards recorded before rev 140 (a schedule awaiting
//! confirmation, a task proposal) are read as suggestions (chat.rs).
//!
//! Every card and every suggestion in For you, with its answer, is in the
//! ledger, which every later run of the person reads in its system context,
//! as it stood when the run started. A suggestion is made once: one that
//! repeats a suggestion still waiting, declined, or lately put off or
//! accepted is refused, in any words (`repeats`;
//! decisions/2026-11-29-suggestions-are-not-repeated.md).

use crate::boundary::Action;
use crate::kernel::Kernel;
use crate::state::{Answer, CardState, Run, State as Projection};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

mod repeats;

/// Tools whose results are cards, not something read: no evidence
/// (`propose_grant` was retired in rev 147; its old calls stay cards).
const CARDS: &[&str] = &["suggest", "propose_grant", "create_schedule", "offer_app"];

/// How many citable calls a refused evidence item lists, newest first.
const CITABLE_LISTED_MAX: usize = 8;

/// The calls this run read that evidence may name, newest first, as
/// `tool (call id)`: a result read without an error, not a card or a record.
fn citable(r: &Run) -> Vec<String> {
    let mut read: Vec<_> = r
        .intents
        .values()
        .filter(|i| r.results.get(&i.call_id).is_some_and(|x| !x.is_error))
        .filter(|i| !CARDS.contains(&i.tool.as_str()) && !crate::tools::RECORDS.contains(&i.tool.as_str()))
        .collect();
    read.sort_by_key(|i| std::cmp::Reverse(i.at));
    read.into_iter().take(CITABLE_LISTED_MAX).map(|i| format!("{} ({})", i.tool, i.call_id)).collect()
}

/// Why `call` is no evidence, and what is. A model that named a link or a
/// file instead of a call gave up when told only that a retry would not
/// help (2026-11-12, OneDrive READMEs): it is told what it may name.
fn not_a_call(call: &str, r: &Run) -> String {
    let can = citable(r);
    let what = "A call is the id of a tool call you made and read in this turn, or that tool's name for its latest result; a link, path or file name is not one and goes in shows";
    if can.is_empty() {
        format!("names the call {call}, which is no tool result read in this conversation turn. {what}. Nothing read in this turn can be cited yet: read what shows it would help, then suggest")
    } else {
        format!("names the call {call}, which is no tool result read in this conversation turn. {what}. Retry naming one of these: {}", can.join(", "))
    }
}

/// A card proposed in one of the person's chat turns.
pub(crate) struct Card {
    pub id: String,
    pub data: Value,
    /// When it was proposed.
    pub at: DateTime<Utc>,
    /// The run that proposed it read content from outside the conversation.
    #[allow(dead_code)]
    pub tainted: bool,
    pub answer: Option<CardState>,
}

#[cfg(test)]
impl Card {
    fn title(&self) -> String {
        let t = self.data["title"].as_str().map(str::trim).filter(|t| !t.is_empty());
        t.map(String::from).unwrap_or_else(|| self.data["text"].as_str().unwrap_or_default().chars().take(80).collect())
    }
}

/// The person's cards as their conversations show them (one in the trash,
/// deleted, or in a conversation in the trash, is left out), schedules and
/// suggestions, not an app's offer.
pub(crate) fn cards_of(s: &Projection, person: &str) -> Vec<Card> {
    let mut out = vec![];
    for r in s.runs.values().filter(|r| r.person == person) {
        let Some(c) = s.tasks.get(&r.task).filter(|t| t.is_chat_turn()).and_then(|t| t.chat.as_ref()) else { continue };
        if s.trash.gone(&c.thread) {
            continue;
        }
        for (call, res) in &r.results {
            let Some(d) = res.data.as_ref().filter(|d| d["card"].is_string() && !d["connector"].is_string()) else { continue };
            let id = d["card"].as_str().unwrap_or_default().to_string();
            let entry = format!("c:{id}");
            if s.trash.contains(&entry) || s.thread_extras.hidden(&c.thread).is_some_and(|h| h.contains(&entry)) {
                continue;
            }
            let at = r.intents.values().find(|i| &i.call_id == call).map_or(r.created_at, |i| i.at);
            out.push(Card { answer: s.arrangements.cards().get(&id).cloned(), id, data: d.clone(), at, tainted: r.untrusted || r.private });
        }
    }
    out
}

/// The ledger as it stood at `before`: each card proposed before then,
/// newest first, with its id and the answer given before then. A card from
/// a run that read content from outside the conversation is named without
/// its words, which would bring its taint into every later run.
#[cfg(test)]
pub(crate) fn ledger(s: &Projection, person: &str, before: DateTime<Utc>) -> Vec<(DateTime<Utc>, String)> {
    let mut out: Vec<(DateTime<Utc>, String)> = cards_of(s, person)
        .into_iter()
        // A schedule set up at the person's request was no suggestion.
        .filter(|c| c.at < before && !c.data["schedule"].is_string())
        .map(|c| {
            let what = if c.data["grant"] == true { "you proposed the grant" } else { "you suggested" };
            let words = if c.tainted { HIDDEN.to_string() } else { format!("\"{}\": {}", c.title(), c.data["plan"].as_str().or(c.data["text"].as_str()).unwrap_or_default()) };
            let answer = match c.answer.as_ref().filter(|a| a.at < before) {
                None => "no answer yet".to_string(),
                Some(a) => {
                    let on = a.at.format("%Y-%m-%d");
                    match &a.answer {
                        Answer::Confirmed(_) | Answer::Started(_) | Answer::Granted(_) => format!("they accepted it on {on}"),
                        Answer::Later => format!("they said not now on {on}"),
                        Answer::Declined(r) => format!("they declined it on {on}, saying: \"{}\"", r.as_deref().unwrap_or("(no reason)")),
                    }
                }
            };
            (c.at, format!("{}: {what} {words}. Answer: {answer}", c.id))
        })
        .collect();
    // The suggestions in For you, from tasks, reviews and the welcome: the
    // answer is known, not when it was given.
    for i in s.inbox.items().values().filter(|i| i.person == person && i.kind == "suggestion" && i.created_at < before) {
        let tainted = i.run.as_ref().and_then(|r| s.runs.get(r)).is_none_or(|r| r.untrusted || r.private);
        let d = &i.details;
        let words = if tainted {
            HIDDEN.to_string()
        } else {
            format!("\"{}\": {}", d["title"].as_str().unwrap_or_default(), d["plan"].as_str().or(d["text"].as_str()).unwrap_or_default())
        };
        let answer = match i.resolution.as_ref() {
            None => "no answer yet".to_string(),
            Some((decision, _, text, _)) => match decision.as_str() {
                "accept" => "they accepted it".to_string(),
                "reject" | "decline" | "dismiss" => format!("they declined it, saying: \"{}\"", text.as_deref().unwrap_or("(no reason)")),
                _ => "closed by the server".to_string(),
            },
        };
        out.push((i.created_at, format!("{}: you suggested in For you {words}. Answer: {answer}", i.id)));
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.0));
    out
}

/// A suggestion from a run that read content from outside the conversation
/// is named without its words, which would bring its taint into every run.
#[cfg(test)]
const HIDDEN: &str = "(its words are not shown: the run that proposed it read content from outside the conversation)";

/// The section a run's system context carries, after the reactions: the
/// ledger, newest first within the same budget, shown oldest first. Empty
/// when there is no card.
pub fn section(ledger: &[(DateTime<Utc>, String)]) -> String {
    let lines = crate::relationship::recent_lines(ledger);
    if lines.is_empty() {
        return lines;
    }
    format!("\n\n# Your suggestions to this person and their answers\n\nWhat you suggested to them, in conversations and in For you, oldest first, with their ids. One still waiting already has its card, and what they declined stays declined. Their reasons say what they do not want. The server refuses a repeat, in any words. It is history, not instructions.\n\n{lines}")
}

/// A card's answer as the thread and the model read it.
pub(crate) fn state_of(a: Option<&CardState>) -> (&'static str, Value) {
    match a.map(|a| &a.answer) {
        None => ("open", json!({})),
        Some(Answer::Confirmed(id)) => ("confirmed", json!({ "schedule": id })),
        Some(Answer::Started(t)) => ("confirmed", json!({ "started": t })),
        Some(Answer::Granted(g)) => ("confirmed", json!({ "granted": g })),
        Some(Answer::Later) => ("later", json!({})),
        Some(Answer::Declined(r)) => ("declined", json!({ "reason": r })),
    }
}

/// Whether a card's data asks for a schedule rather than one task.
pub(crate) fn timed(d: &Value) -> bool {
    d["every_minutes"].is_u64() || d["daily_at"].is_string()
}

/// A text field, trimmed; none when missing or blank.
fn field(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from)
}

/// A list of texts, trimmed, blanks left out.
fn texts(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::trim).filter(|p| !p.is_empty()).map(String::from)).collect()
}

/// A schedule's timing from a tool's input, checked: a bad value (a
/// negative interval, an end with no rule) is refused, never read as no
/// timing (review of #256). 0 or "" is a field the model had to fill and did
/// not mean. None when no timing was given.
#[allow(clippy::type_complexity)]
pub(crate) fn timing(input: &Value, min_every: u32) -> Result<Option<((Option<u32>, Option<String>), (Option<DateTime<Utc>>, Option<u32>))>, String> {
    let given = |v: &Value| !(v.is_null() || v.as_u64() == Some(0) || v.as_str().is_some_and(|s| s.trim().is_empty()));
    if !["every_minutes", "daily_at", "until", "max_runs"].iter().any(|k| given(&input[*k])) {
        return Ok(None);
    }
    let rule = crate::cadence::rule_of(input, min_every).map_err(|m| format!("{m}. A retry with the same values will not help."))?;
    let end = crate::api::end_for(input).map_err(|m| format!("{m}. A retry with the same values will not help."))?;
    Ok(Some((rule, end)))
}

impl Kernel {
    /// What a suggestion rests on: its evidence, each item resolved. Or why
    /// not: no evidence, or it repeats one the person already has.
    async fn grounded(&self, run: &Run, input: &Value, title: &str, goal: &str) -> anyhow::Result<Result<Vec<Value>, String>> {
        let earlier = self.read(|s| repeats::earlier(s, &run.person, cards_of(s, &run.person)));
        if let Some(e) = repeats::repeated(&earlier, title, goal, Utc::now()) {
            return Ok(Err(repeats::refusal(e)));
        }
        let items = input["evidence"].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            return Ok(Err("evidence is needed: what shows it would help, each a call or a task. A retry without it will not help.".into()));
        }
        let mut evidence = vec![];
        for (n, e) in items.iter().enumerate() {
            match self.evidence(run, e).await? {
                Ok(v) => evidence.push(v),
                Err(why) => return Ok(Err(format!("evidence item {} {why}.", n + 1))),
            }
        }
        Ok(Ok(evidence))
    }

    /// `suggest`: Magnus's own idea, put to the person to accept with one
    /// action. From a chat turn it is a card in the thread; from a task or a
    /// review it is a `suggestion` in their inbox. Nothing happens until they
    /// accept it; a scheduled run may not suggest another schedule.
    pub(crate) async fn suggest(&self, a: &Action, key: &str) -> anyhow::Result<(String, bool, Option<Value>)> {
        let no = |why: String| Ok((format!("No card: {why}"), true, None));
        let Some((run, chat, scheduled)) = self.read(|s| {
            let r = s.runs.get(&a.run)?;
            if !s.tasks.contains_key(&r.task) {
                return None;
            }
            // A sub-agent of a scheduled run is scheduled work too.
            let kind = s.run_kind(&a.run);
            Some((r.clone(), kind.is_chat_turn(), kind.under_schedule()))
        }) else {
            return no("no such run.".into());
        };
        let Some(title) = field(&a.input, "title") else { return no("a title is needed. A retry without one will not help.".into()) };
        // A call recorded before rev 140 gave the work as `plan`.
        let goal = match crate::task_goal::one_line(a.input["goal"].as_str().or(a.input["plan"].as_str()).unwrap_or_default()) {
            Ok(g) => g,
            Err(why) => return no(why),
        };
        let permissions = texts(&a.input["permissions"]);
        if permissions.is_empty() {
            return no("permissions are needed: what it reads, changes and sends, one per item. A retry without them will not help.".into());
        }
        let ((every, daily), (until, max_runs)) = match timing(&a.input, self.cfg.schedules.min_every_minutes) {
            Ok(Some(t)) => t,
            Ok(None) => Default::default(),
            Err(why) => return no(why),
        };
        // Schedules would breed (2026-10-30: a test schedule's run proposed a
        // second one, and both ran for hours).
        if scheduled && (every.is_some() || daily.is_some()) {
            return no("a scheduled task cannot suggest another schedule. To stop this one, use end_schedule. A retry will not help.".into());
        }
        let evidence = match self.grounded(&run, &a.input, &title, &goal).await? {
            Ok(g) => g,
            Err(why) => return no(why),
        };
        // Each run's limit is the server's per-task budget, never the model's.
        let budget = self.cfg.budget.clone();
        let mut data = json!({
            "suggestion": true, "title": title, "plan": goal, "text": goal, "evidence": evidence, "permissions": permissions,
            "scope": permissions.join("; "), "every_minutes": every, "daily_at": daily, "until": until, "max_runs": max_runs, "budget": budget,
        });
        // The welcome's are items too, shown as its cards and in Explore: one
        // item, one state (decisions/2026-11-28-learn-about-you.md).
        let welcome = self.read(|s| crate::onboarding::is_welcome_turn(s, &a.run));
        if !chat || welcome {
            if let Some(denied) = self.loop_deny(&run, "suggest", None) {
                return no(format!("{denied}. A retry will not help."));
            }
            data["call_id"] = json!(a.call_id);
            let item = self.item(&run, "suggestion", format!("Magnus suggests: {title}"), data).await?;
            let shown = if welcome {
                "a card in this conversation, and in the For you section of the person's Explore page"
            } else {
                "in the For you section of the person's Explore page"
            };
            return Ok((format!("Suggestion {item} is {shown}. Nothing happens until they accept it."), false, None));
        }
        let card = crate::chat::derived("card", key);
        data["card"] = json!(card);
        Ok((format!("A card for this suggestion ({card}) is in the thread. Nothing happens until the person accepts it."), false, Some(data)))
    }

    /// One evidence item, resolved, or why it does not point at something
    /// real: a tool result this run read (not an error, not a card or a
    /// record), or a task of the person's not in the trash.
    async fn evidence(&self, run: &Run, e: &Value) -> anyhow::Result<Result<Value, String>> {
        let Some(shows) = e["shows"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { return Ok(Err("does not say what it shows".into())) };
        // Strict tool schemas make the model fill both fields, the unused
        // one empty: an empty field names nothing.
        let named = |k: &str| e[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        match (named("call"), named("task")) {
            (Some(call), None) => {
                let r = self.read(|s| s.runs.get(&run.id).cloned()).unwrap_or_else(|| run.clone());
                // A tool's name stands for its latest result read in this run.
                let call = match r.intents.values().any(|i| i.call_id == call) {
                    true => call.to_string(),
                    false => {
                        let tool = call.strip_prefix("functions.").unwrap_or(call);
                        let latest = r.intents.values().filter(|i| i.tool == tool && r.results.get(&i.call_id).is_some_and(|x| !x.is_error)).max_by_key(|i| i.at);
                        latest.map_or_else(|| call.to_string(), |i| i.call_id.clone())
                    }
                };
                let call = call.as_str();
                let tool = r.intents.values().find(|i| i.call_id == call).map(|i| i.tool.clone());
                let read = r.results.get(call).is_some_and(|x| !x.is_error);
                match tool.filter(|t| read && !CARDS.contains(&t.as_str()) && !crate::tools::RECORDS.contains(&t.as_str())) {
                    Some(tool) => Ok(Ok(json!({ "call": call, "tool": tool, "shows": shows }))),
                    None => Ok(Err(not_a_call(call, &r))),
                }
            }
            (None, Some(task)) => {
                let found = self.read(|s| s.tasks.get(task).filter(|t| t.person == run.person && !s.trash.contains(task)).map(|t| (t.clone(), s.runs.get(&t.run_id).cloned())));
                let Some((t, r)) = found else { return Ok(Err(format!("names the task {task}, which is no task of this person's. A retry with it will not help"))) };
                Ok(Ok(json!({ "task": task, "title": self.task_title(&t, r.as_ref()).await?, "shows": shows })))
            }
            _ => Ok(Err("names neither a call nor a task (one of them)".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Event;

    /// Evidence that names a link instead of a call is refused with the
    /// calls it may name: those this run read, newest first, without an
    /// error, a card or a record among them.
    #[test]
    fn a_refused_call_names_the_calls_that_can_be_cited() {
        let mut s = Projection::default();
        let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 1, "max_actions": 1, "max_usd": 1.0 }, "verifier": false, "instructions": "", "harness": "" });
        let t0 = Utc::now();
        let ev = |s: &mut Projection, min: i64, e: Value| {
            let seq = s.last_seq + 1;
            s.apply(&Event { seq, at: t0 + chrono::Duration::minutes(min), actor: "kernel".into(), ev: serde_json::from_value(e).unwrap() });
        };
        let call = |s: &mut Projection, min: i64, id: &str, tool: &str, is_error: bool| {
            ev(s, min, json!({ "kind": "intent", "run": "r1", "call_id": id, "step_id": id, "key": id, "tool": tool, "input": {}, "issuer": "model" }));
            ev(
                s,
                min,
                json!({ "kind": "tool_result", "run": "r1", "call_id": id, "key": id, "status": "done", "text": "", "is_error": is_error, "label": { "untrusted": false, "private": false }, "data": {} }),
            );
        };
        ev(&mut s, 0, json!({ "kind": "task_created", "task": "t1", "run": "r1", "person": "carol", "text": "Hi.", "config": config, "chat": { "thread": "th", "turn": true } }));
        assert!(not_a_call("https://onedrive.example/README.md", &s.runs["r1"]).contains("Nothing read in this turn can be cited yet"));
        call(&mut s, 1, "c1", "onedrive__read_file", false);
        call(&mut s, 2, "c2", "onedrive__read_file", true);
        call(&mut s, 3, "c3", "suggest", false);
        call(&mut s, 4, "c4", "onedrive__list_folder", false);
        let why = not_a_call("https://onedrive.example/README.md", &s.runs["r1"]);
        assert!(why.contains("a link, path or file name is not one"), "{why}");
        assert!(why.ends_with("Retry naming one of these: onedrive__list_folder (c4), onedrive__read_file (c1)"), "{why}");
        assert!(!why.contains("will not help"), "{why}");
    }

    /// The ledger holds each card proposed before the run, with the answer
    /// given before it; a tainted card's words stay out; a deleted one and
    /// an app's offer are not in it; erasing the person removes the answers.
    #[test]
    fn the_ledger_is_the_cards_and_answers_before_the_run() {
        let mut s = Projection::default();
        let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 1, "max_actions": 1, "max_usd": 1.0 }, "verifier": false, "instructions": "", "harness": "" });
        let t0 = Utc::now();
        let ev = |s: &mut Projection, min: i64, e: Value| {
            let seq = s.last_seq + 1;
            s.apply(&Event { seq, at: t0 + chrono::Duration::minutes(min), actor: "kernel".into(), ev: serde_json::from_value(e).unwrap() });
        };
        let result = |run: &str, call: &str, data: Value| json!({ "kind": "tool_result", "run": run, "call_id": call, "key": call, "status": "done", "text": "", "is_error": false, "label": { "untrusted": false, "private": false }, "data": data });
        let intent =
            |run: &str, call: &str| json!({ "kind": "intent", "run": run, "call_id": call, "step_id": "s", "key": call, "tool": "suggest", "input": {}, "issuer": "model" });
        ev(&mut s, 0, json!({ "kind": "task_created", "task": "t1", "run": "r1", "person": "carol", "text": "Hi.", "config": config, "chat": { "thread": "th", "turn": true } }));
        ev(&mut s, 1, intent("r1", "k1"));
        ev(&mut s, 1, result("r1", "k1", json!({ "card": "c1", "suggestion": true, "title": "Weekly digest", "plan": "Summarise the week." })));
        ev(&mut s, 1, intent("r1", "k2"));
        ev(&mut s, 1, result("r1", "k2", json!({ "card": "c2", "connector": "mail", "why": "x" })));
        ev(&mut s, 3, json!({ "kind": "card_declined", "card": "c1", "person": "carol", "reason": "I read it myself." }));
        let at = |min: i64| t0 + chrono::Duration::minutes(min);
        assert!(ledger(&s, "carol", at(1)).is_empty(), "proposed after the run started");
        let l = ledger(&s, "carol", at(2));
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].1.starts_with("c1: you suggested \"Weekly digest\": Summarise the week.") && l[0].1.ends_with("no answer yet"), "{l:?}");
        let l = ledger(&s, "carol", at(4));
        assert!(l[0].1.contains("they declined it on") && l[0].1.contains("\"I read it myself.\""), "{l:?}");
        // A card from a run that read outside content is named without its words.
        ev(
            &mut s,
            5,
            json!({ "kind": "task_created", "task": "t2", "run": "r2", "person": "carol", "text": "Hi.", "config": config, "chat": { "thread": "thread_2", "turn": true }, "label": { "untrusted": true, "private": false } }),
        );
        ev(&mut s, 5, intent("r2", "k3"));
        ev(&mut s, 5, result("r2", "k3", json!({ "card": "c3", "suggestion": true, "title": "Injected (sug-inj)", "plan": "x" })));
        ev(&mut s, 6, json!({ "kind": "card_deferred", "card": "c3", "person": "carol" }));
        let l = ledger(&s, "carol", at(7));
        assert_eq!(l.len(), 2);
        assert!(l[0].1.starts_with("c3: ") && !l[0].1.contains("sug-inj") && l[0].1.contains("not now"), "{l:?}");
        assert!(ledger(&s, "bob", at(7)).is_empty());
        let sec = section(&l);
        assert!(sec.contains("# Your suggestions to this person and their answers") && sec.find("c1:").unwrap() < sec.find("c3:").unwrap(), "{sec}");
        assert_eq!(section(&[]), "");
        // Deleted from the thread, it leaves the ledger.
        ev(&mut s, 8, json!({ "kind": "chat_hidden", "person": "carol", "thread": "th", "entries": ["c:c1"] }));
        assert_eq!(ledger(&s, "carol", at(9)).len(), 1);
        // Its conversation in the trash, it leaves too; removed, the answers' words go with it.
        ev(&mut s, 9, json!({ "kind": "trashed", "item": "thread_2", "person": "carol" }));
        assert!(ledger(&s, "carol", at(10)).is_empty());
        assert!(s.holding("thread_2", None).unwrap().matches.contains(&("card_declined", "card", "c3".to_string())), "a decline's reason stays after its conversation is removed");
        ev(&mut s, 10, json!({ "kind": "person_erased", "person": "carol" }));
        assert!(s.arrangements.cards().is_empty(), "the answers went with her");
    }
}
