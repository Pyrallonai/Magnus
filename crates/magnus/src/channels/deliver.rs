//! What goes out on a channel, for each linked account: what Magnus says in
//! the person's channel conversation (its answers and the results of the
//! work they started there), the asks waiting on them, and, once an ask is
//! decided anywhere, the outcome on its message.
//!
//! Asks keep the app's hours (`proactive::settings`): none goes out in the
//! person's quiet hours, and one whose notice is held (`notify_at`: an
//! interruption posted in quiet hours, or past the day's interruption
//! budget, which the loop already turned into an observation that never
//! goes out) waits until then. An ask made before the account was linked
//! stays in the app.

use super::outbox::{self, Sent};
use super::{Ask, Binding, Change, Outbound};
use crate::chat_thread::Kind;
use crate::events::Ev;
use crate::kernel::Kernel;
use crate::state::{Item, State};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// How often each channel looks for what to send.
pub const DELIVER_EVERY_SECS: Duration = Duration::from_secs(3);
/// The most of an ask's own words a channel message carries.
const ASK_SUMMARY_MAX_CHARS: usize = 3000;

/// The state each linked person's conversation was last read at, so a
/// sweep reads only those that may have changed.
#[derive(Default)]
pub struct Seen(HashMap<String, i64>);

/// One look at everything a channel should send now.
pub async fn sweep(k: &Arc<Kernel>, out: &dyn Outbound, seen: &mut Seen, now: DateTime<Utc>) {
    for b in k.read(|s| s.channels.bindings(out.id())) {
        let seq = k.seq_for_person(&b.person);
        if seen.0.get(&b.person) != Some(&seq) {
            match replies(k, out, &b, now).await {
                // All out, or given up: nothing to look at until it changes.
                Ok(false) => {
                    seen.0.insert(b.person.clone(), seq);
                }
                Ok(true) => {}
                Err(e) => tracing::warn!("{}: what Magnus said to {} was not sent: {e:#}", out.id(), b.person),
            }
        }
        if let Err(e) = asks(k, out, &b, now).await {
            tracing::warn!("{}: an ask for {} was not sent: {e:#}", out.id(), b.person);
        }
        if let Err(e) = settle(k, out, &b, now).await {
            tracing::warn!("{}: a decided ask for {} was not shown: {e:#}", out.id(), b.person);
        }
        if let Err(e) = work_outcomes(k, out, &b, now).await {
            tracing::warn!("{}: a completed objective for {} was not sent: {e:#}", out.id(), b.person);
        }
        if let Err(e) = crate::morning_brief::maybe_deliver(k, out, &b, now).await {
            tracing::warn!("{}: morning brief for {} was not sent: {e:#}", out.id(), b.person);
        }
    }
}

/// Deliver terminal outcomes of `open_work` items explicitly bound to this
/// channel (`channel_origin.channel == out.id() && !quiet`), deduplicating
/// 1:1 DM completions already delivered by `replies()` and routing multi-party
/// Slack `@mention` / Email CC completions to their originating thread after
/// outbound screening.
async fn work_outcomes(k: &Arc<Kernel>, out: &dyn Outbound, b: &Binding, now: DateTime<Utc>) -> Result<()> {
    let channel = out.id();
    let dm_thread = k.read(|s| s.channels.thread_of(&b.person, channel).map(String::from));
    let dm_entries = match dm_thread.as_deref() {
        Some(t) => k.thread_entries(&b.person, t).await?.unwrap_or_default(),
        None => Vec::new(),
    };
    let pending = k.read(|s| {
        s.open_work
            .of(&b.person)
            .filter(|w| {
                w.status == crate::open_work::Status::Done
                    && w.owner_control.is_none()
                    && w.changed >= b.at
                    && w.channel_origin.as_ref().is_some_and(|o| o.channel == channel && !o.quiet)
                    && !s.channels.was_delivered(&b.person, channel, &format!("work_done:{}", w.id))
                    && !s.channels.outbox.gave_up(&b.person, channel, &outbox::entry_key(&format!("work_done:{}", w.id)))
            })
            .filter_map(|w| {
                let origin = w.channel_origin.clone()?;
                let resolving_run = s.runs.get(&w.run).cloned();
                let resolving_task = resolving_run.as_ref().map(|r| r.task.clone());
                let is_private = w.label.private || resolving_run.as_ref().is_some_and(|r| r.private);
                Some((w.id.clone(), w.evidence_refs.len(), w.thread.clone(), origin, resolving_run, resolving_task, is_private))
            })
            .collect::<Vec<_>>()
    });
    for (work_id, evidence_count, item_thread, origin, resolving_run, resolving_task, is_private) in pending {
        let entry_id = format!("work_done:{work_id}");
        if origin.chat.is_none() && dm_thread.is_some() && item_thread == dm_thread {
            let already_in_dm = resolving_task
                .as_deref()
                .is_some_and(|tid| dm_entries.iter().any(|e| matches!(e.kind, Kind::Answer | Kind::Turn | Kind::Result) && e.task_id.as_deref() == Some(tid)));
            if already_in_dm {
                let c = Change::Delivered { person: b.person.clone(), channel: channel.into(), entry: entry_id };
                k.emit(&format!("channel:{channel}"), Ev::Channel(c)).await?;
                continue;
            }
        }
        let key = outbox::entry_key(&entry_id);
        let what = k.open_work_one_json(&b.person, &work_id).await.ok().flatten().and_then(|v| v["what"].as_str().map(String::from)).unwrap_or_else(|| work_id.clone());
        let base_text = if evidence_count > 0 {
            format!("Completed objective: {what} ({evidence_count} verified output{}).", if evidence_count == 1 { "" } else { "s" })
        } else {
            format!("Completed objective: {what}.")
        };
        let scrub_flagged = crate::compartment::query_gate::scrub_check(&base_text).is_some();
        let (target_binding, target_thread, send_text) = if origin.chat.is_some() && channel != crate::channels::email_cc::CHANNEL {
            let gate_ok = !scrub_flagged
                && !is_private
                && match resolving_run.as_ref() {
                    Some(r) => matches!(k.release_answer(r, &r.task, &base_text, vec![]).await, crate::shared::post_check::Gate::Post),
                    None => true,
                };
            if gate_ok {
                if let Some((tb, tt)) = out.origin_target(b, &origin) {
                    (tb, tt, base_text)
                } else {
                    (b.clone(), None, base_text)
                }
            } else {
                let safe_body = if scrub_flagged { "Completed objective (open Magnus to view sensitive details).".to_string() } else { base_text };
                (b.clone(), None, format!("Your completed objective for the thread stayed with you:\n\n{safe_body}"))
            }
        } else if origin.chat.is_some() && channel == crate::channels::email_cc::CHANNEL {
            let safe_body = if scrub_flagged { "Completed objective (open Magnus to view sensitive details).".to_string() } else { base_text };
            (b.clone(), origin.thread.clone(), safe_body)
        } else {
            (b.clone(), None, base_text)
        };
        match outbox::send(k, out, &target_binding, target_thread.as_deref(), &key, &send_text, now, None).await? {
            Sent::Done => {
                let c = Change::Delivered { person: b.person.clone(), channel: channel.into(), entry: entry_id };
                k.emit(&format!("channel:{channel}"), Ev::Channel(c)).await?;
            }
            Sent::Waiting | Sent::GaveUp(_) => {}
        }
    }
    Ok(())
}

/// Magnus's messages in the person's channel conversation since they
/// linked: each answer once its turn ended, and each result of work it
/// started, through the outbox, in order: one not out yet holds back those
/// after it. Whether one is still waiting for its next try.
async fn replies(k: &Arc<Kernel>, out: &dyn Outbound, b: &Binding, now: DateTime<Utc>) -> Result<bool> {
    let Some(thread) = k.read(|s| s.channels.thread_of(&b.person, out.id()).map(String::from)) else { return Ok(false) };
    let Some(entries) = k.thread_entries(&b.person, &thread).await? else { return Ok(false) };
    let title = super::title(out.id());
    for e in entries.iter().filter(|e| matches!(e.kind, Kind::Answer | Kind::Turn | Kind::Result) && e.at.is_some_and(|at| at >= b.at)) {
        let key = outbox::entry_key(&e.id);
        if k.read(|s| s.channels.was_delivered(&b.person, out.id(), &e.id) || s.channels.outbox.gave_up(&b.person, out.id(), &key)) {
            continue;
        }
        let tell = outbox::Tell { summary: format!("Magnus could not send you a message on {title}. It is in your {title} conversation in the app."), task: None };
        match outbox::send(k, out, b, None, &key, &e.text(), now, Some(tell)).await? {
            Sent::Done => {
                let c = Change::Delivered { person: b.person.clone(), channel: out.id().into(), entry: e.id.clone() };
                k.emit(&format!("channel:{}", out.id()), Ev::Channel(c)).await?;
            }
            Sent::Waiting => return Ok(true),
            Sent::GaveUp(_) => {}
        }
    }
    Ok(false)
}

/// Whether an item is an ask a channel carries: an approval, an
/// interruption, a 1-tap peer_ask, a browser takeover_request, an active
/// undo grace-window notice, or anything a run is stopped waiting on.
fn carried(s: &State, i: &Item) -> bool {
    let active_grace =
        i.details["reason"].as_str() == Some("grace_window") && i.details["staged_id"].as_str().is_some_and(|sid| s.staged.get(sid).is_some_and(|st| st.resolution.is_none()));
    i.kind == "approval" || i.kind == "interrupt" || i.kind == "peer_ask" || i.kind == "takeover_request" || active_grace || crate::inbox::blocking(s, i)
}

/// The asks to send the account now: open, theirs, made since they linked,
/// not sent yet, and due by the person's hours.
pub fn due(s: &State, proactive: &crate::config::Proactive, channel: &str, b: &Binding, now: DateTime<Utc>) -> Vec<Item> {
    let prefs = s.identity.preferences_of(&b.person).cloned().unwrap_or(serde_json::Value::Null);
    let hours = crate::proactive::settings(proactive, &prefs);
    if crate::proactive::quiet_ends_at(now, hours.tz, hours.quiet).is_some() {
        return vec![];
    }
    let held = |i: &Item| i.details["notify_at"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).is_some_and(|t| t > now);
    let mut v: Vec<Item> = s
        .inbox
        .items()
        .values()
        .filter(|i| i.person == b.person && i.resolution.is_none() && i.created_at >= b.at && s.channels.ask(channel, &i.id).is_none())
        .filter(|i| !s.channels.outbox.gave_up(&b.person, channel, &outbox::ask_key(&i.id)))
        .filter(|i| carried(s, i) && !held(i))
        .cloned()
        .collect();
    v.sort_by_key(|i| i.created_at);
    v
}

/// The ask as a channel puts it.
pub fn ask_of(k: &Kernel, i: &Item) -> Ask {
    let summary: String = i.summary.chars().take(ASK_SUMMARY_MAX_CHARS).collect();
    let decide = i.kind == "approval" || i.kind == "workflow_gate" || i.kind == "peer_ask";
    let is_grace = i.details["reason"].as_str() == Some("grace_window");
    let grace_rev = if is_grace { i.details["staged_id"].as_str().map_or(0, |sid| k.read(|s| s.staged.get(sid).map_or(0, |st| st.revision))) } else { 0 };
    let text = if is_grace {
        let secs = i.details["grace_window_secs"].as_u64().unwrap_or(0);
        format!("Scheduled auto-send ({secs}s undo window): {summary}\n\nCancel now to stop it, send immediately, or open Magnus to edit.")
    } else if i.kind == "peer_ask" {
        let excerpt: String = i.details["text"].as_str().unwrap_or_default().chars().take(400).collect();
        if excerpt.is_empty() {
            format!("Peer request: {summary}")
        } else {
            format!("Peer request: {summary}\n\n{excerpt}")
        }
    } else if i.kind == "takeover_request" {
        format!("Magnus needs a quick browser step: {summary}\n\nOpen your computer in Magnus to take control.")
    } else if decide {
        let consequence = crate::inbox::consequence(i).map(|c| format!("\n\n{c}")).unwrap_or_default();
        format!("Magnus asks you to allow this:\n{summary}{consequence}")
    } else if i.kind == "interrupt" {
        format!("Magnus: {summary}")
    } else if let Some(opts) = i.details["options"].as_array().filter(|a| !a.is_empty()) {
        let numbered: Vec<String> = opts.iter().enumerate().filter_map(|(idx, v)| v.as_str().map(|s| format!("{}. {s}", idx + 1))).collect();
        format!("Magnus needs you: {summary}\n\n{}", numbered.join("\n"))
    } else {
        format!("Magnus needs you: {summary}\n\nAnswer it in the Magnus app.")
    };
    let mut actions: Vec<super::AskButton> = Vec::new();
    if is_grace {
        actions.push(super::AskButton { label: "Cancel send".into(), action: format!("grace_cancel:{grace_rev}"), style: "danger" });
        actions.push(super::AskButton { label: "Send now".into(), action: format!("grace_send_now:{grace_rev}"), style: "primary" });
    } else if i.kind == "peer_ask" {
        actions.push(super::AskButton { label: "Approve".into(), action: "approve".into(), style: "primary" });
        if i.details["asked_by"].as_str().is_some_and(|s| !s.is_empty()) {
            actions.push(super::AskButton { label: "Always allow".into(), action: "always".into(), style: "" });
        }
        actions.push(super::AskButton { label: "Reject".into(), action: "reject".into(), style: "danger" });
    } else if decide {
        actions.push(super::AskButton { label: "Approve".into(), action: "approve".into(), style: "primary" });
        actions.push(super::AskButton { label: "Reject".into(), action: "reject".into(), style: "danger" });
    } else if i.kind == "question" {
        if let Some(opts) = i.details["options"].as_array() {
            for (idx, opt) in opts.iter().take(4).enumerate() {
                if let Some(lbl) = opt.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    actions.push(super::AskButton { label: lbl.chars().take(32).collect(), action: format!("opt:{idx}"), style: if idx == 0 { "primary" } else { "" } });
                }
            }
        }
    }
    let signed_links: Vec<(String, String)> =
        actions.iter().filter_map(|btn| super::decide_link::build_url(k, &i.person, &i.id, &btn.action, &btn.label, grace_rev).map(|url| (btn.label.clone(), url))).collect();
    let open_url = k.cfg.server.public_url.as_ref().map(|u| {
        if i.kind == "takeover_request" {
            format!("{}/#/computer", u.as_str())
        } else if is_grace {
            format!("{}/#/briefing", u.as_str())
        } else if decide {
            u.approve(Some(&i.id))
        } else {
            format!("{}/#/inbox", u.as_str())
        }
    });
    Ask { item: i.id.clone(), text, decide, actions, open_url, signed_links }
}

async fn asks(k: &Arc<Kernel>, out: &dyn Outbound, b: &Binding, now: DateTime<Utc>) -> Result<()> {
    for i in k.read(|s| due(s, &k.cfg.proactive, out.id(), b, now)) {
        let key = outbox::ask_key(&i.id);
        if !outbox::due(k, &b.person, out.id(), &key, now) {
            continue;
        }
        // An ask given up stays in the app, where it was all along.
        match out.ask(b, &ask_of(k, &i)).await {
            Ok(message) => {
                let c = Change::AskSent { person: b.person.clone(), channel: out.id().into(), item: i.id.clone(), chat: b.chat.clone(), message };
                k.emit(&format!("channel:{}", out.id()), Ev::Channel(c)).await?;
            }
            Err(e) => {
                outbox::failed(k, out.id(), &b.person, &key, format!("{e:#}"), now, None).await?;
            }
        }
    }
    Ok(())
}

/// How a decided item's message reads now, on `channel`: its ask and the
/// outcome. None while it is open.
pub fn settled_text(k: &Kernel, channel: &str, item: &str) -> Option<String> {
    k.read(|s| {
        let i = s.inbox.items().get(item)?;
        let (decision, _, text, _) = i.resolution.as_ref()?;
        let outcome = if text.as_deref() == Some(crate::state::inbox::RUN_ENDED_TEXT) {
            "Closed: the task this was for has ended.".to_string()
        } else {
            let done = match decision.as_str() {
                "approve" => "Approved",
                "always" => "Allowed (standing rule saved)",
                "reject" | "decline" => "Rejected",
                "dismiss" => "Dismissed",
                "grace_cancelled" => "Cancelled scheduled send",
                "grace_sent" => "Sent immediately",
                _ => "Answered",
            };
            let place = if s.channels.answered_on(channel, item).is_some() { super::title(channel) } else { "the app" };
            format!("{done} in {place}.")
        };
        Some(format!("{}\n\n{outcome}", ask_of(k, i).text))
    })
}

/// Show the outcome on one ask's message, once it is decided.
pub async fn settle_one(k: &Arc<Kernel>, out: &dyn Outbound, to: &Binding, item: &str, message: &str) -> Result<()> {
    let Some(text) = settled_text(k, out.id(), item) else { return Ok(()) };
    out.settle(to, message, &text).await?;
    let c = Change::AskSettled { person: to.person.clone(), channel: out.id().into(), item: item.into() };
    k.emit(&format!("channel:{}", out.id()), Ev::Channel(c)).await?;
    Ok(())
}

async fn settle(k: &Arc<Kernel>, out: &dyn Outbound, b: &Binding, now: DateTime<Utc>) -> Result<()> {
    for (item, sent) in k.read(|s| s.channels.unsettled(&b.person, out.id())) {
        let key = outbox::settle_key(&item);
        if !outbox::due(k, &b.person, out.id(), &key, now) {
            continue;
        }
        let to = Binding { chat: sent.chat.clone(), ..b.clone() };
        if let Err(e) = settle_one(k, out, &to, &item, &sent.message).await {
            outbox::failed(k, out.id(), &b.person, &key, format!("{e:#}"), now, None).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_ask_and_takeover_request_format_as_unblock_cards() {
        let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
        let peer_item = Item {
            id: "it_peer".into(),
            kind: "peer_ask".into(),
            task: None,
            run: None,
            person: "mo".into(),
            summary: "Alice asked your Magnus in #ops".into(),
            details: json!({ "text": "Can you confirm Q4 forecast?" }),
            created_at: Utc::now(),
            resolution: None,
        };
        assert!(s.k.read(|st| carried(st, &peer_item)));
        let peer_ask = ask_of(&s.k, &peer_item);
        assert!(peer_ask.decide, "peer_ask must render 1-tap Approve/Reject buttons on channels");
        assert!(peer_ask.text.contains("Q4 forecast"));

        let take_item = Item {
            id: "it_take".into(),
            kind: "takeover_request".into(),
            task: None,
            run: None,
            person: "mo".into(),
            summary: "Sign in to portal".into(),
            details: json!({}),
            created_at: Utc::now(),
            resolution: None,
        };
        assert!(s.k.read(|st| carried(st, &take_item)));
        let take_ask = ask_of(&s.k, &take_item);
        assert!(!take_ask.decide);
        assert!(take_ask.text.contains("take control"));
        s.done().await;
    }
}
