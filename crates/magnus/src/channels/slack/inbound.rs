//! What arrives from Slack, once its signature checked out: a DM, an
//! @mention, a button press, the Send to Magnus shortcut, and the app being
//! taken out of a workspace.
//!
//! Who is asking comes from the channel table alone (`who`): a Slack user
//! already bound, or bound now to the one person whose email is the one
//! Slack has confirmed for them. Anyone else is offered a one-time link to
//! claim in the app, and nothing runs. No one is bound by display name.

use super::api::Install;
use super::{account, Slack, APPROVE_ACTION, CHANNEL, LINK_ACTION, REJECT_ACTION, SHORTCUT_CALLBACK};
use crate::channels::intake::{self, Incoming};
use crate::channels::{deliver, turn, Account, Binding, Change, Holder};
use crate::events::Ev;
use crate::kernel::Kernel;
use anyhow::Result;
use chrono::Utc;
use serde_json::Value;
use std::sync::Arc;

/// What an unlinked Slack user reads, beside the button to link.
pub const OFFER: &str =
    "Magnus doesn't know which Magnus account is yours yet. Press the button to link it: it opens Magnus, where you sign in once. The link works once, for 10 minutes.";
/// Said in the DM once a Slack user is bound by their email.
pub const LINKED_BY_EMAIL: &str = "You're linked: this Slack account is your Magnus account, found by your email. Write here as you would in the app.";
/// Said when the shortcut handed a message over.
pub const SENT: &str = "Magnus has it: it's a new task in your Slack conversation with Magnus.";

/// Where a link is offered: the user's DM with Magnus, or shown to them alone
/// in a channel.
pub enum Offer<'a> {
    Direct,
    Whisper(&'a str),
}

/// An event from the Events API.
pub async fn event(k: Arc<Kernel>, v: Value) {
    if let Err(e) = on_event(&k, &v).await {
        tracing::warn!("slack: an event was not handled: {e:#}");
    }
}

/// A press or a shortcut from interactivity.
pub async fn interaction(k: Arc<Kernel>, v: Value) {
    if let Err(e) = on_interaction(&k, &v).await {
        tracing::warn!("slack: an interaction was not handled: {e:#}");
    }
}

fn s<'a>(v: &'a Value, p: &str) -> &'a str {
    v.pointer(p).and_then(Value::as_str).unwrap_or_default()
}

async fn on_event(k: &Arc<Kernel>, v: &Value) -> Result<()> {
    let workspace = s(v, "/team_id");
    let e = &v["event"];
    if s(e, "/type") == "app_uninstalled" {
        return super::install::uninstalled(k, workspace, "channel").await;
    }
    let Some(slack) = Slack::now(k)? else { return Ok(()) };
    let Some(install) = slack.installs.get(workspace) else { return Ok(()) };
    // Magnus's own messages, and edits, joins and the like, are not asks.
    let from_bot = !e["bot_id"].is_null() || s(e, "/user") == install.bot_user;
    match s(e, "/type") {
        // A message with files is a `file_share`; other subtypes are edits and the like.
        "message" if s(e, "/channel_type") == "im" && !from_bot && (e["subtype"].is_null() || s(e, "/subtype") == "file_share") => direct(k, &slack, install, e).await,
        "app_mention" if !from_bot => super::mention::asked(k, &slack, install, e).await,
        _ => Ok(()),
    }
}

/// The person a Slack user is: bound already, or bound now by the email
/// Slack confirmed for them. None after offering them a link to claim.
pub async fn who(k: &Arc<Kernel>, slack: &Slack, install: &Install, user: &str, offer: Offer<'_>) -> Result<Option<Binding>> {
    let id = account(&install.workspace, user);
    if let Some(b) = k.read(|s| s.channels.bound(CHANNEL, &id).cloned()).filter(|b| k.person(&b.person).is_some()) {
        return Ok(Some(b));
    }
    let token = install.bot_token.as_str();
    let them = slack.web.person(token, user).await?;
    if them.is_bot {
        return Ok(None);
    }
    let chat = slack.web.direct(token, user).await?;
    let name = Some(them.name.clone()).filter(|n| !n.is_empty());
    if let Some(person) = them.email.as_deref().and_then(|e| by_email(k, e)) {
        let b = link(k, &person, Account { account: id, chat: chat.clone(), name }).await?;
        slack.web.say(token, &chat, None, LINKED_BY_EMAIL, None).await?;
        return Ok(b);
    }
    let token_for_link = k.channel_links.make(Holder::Account(Account { account: id, chat: chat.clone(), name }), CHANNEL, Utc::now());
    let blocks = offer_blocks(k, &token_for_link);
    match offer {
        Offer::Direct => slack.web.say(token, &chat, None, OFFER, Some(blocks)).await.map(|_| ())?,
        Offer::Whisper(channel) => slack.web.whisper(token, channel, user, OFFER, Some(blocks)).await?,
    }
    Ok(None)
}

/// The one person whose email is `email`, if exactly one is.
fn by_email(k: &Kernel, email: &str) -> Option<String> {
    let found: Vec<String> =
        k.accounts.local_people().into_iter().filter(|(_, p)| p.email.as_deref().is_some_and(|e| e.trim().eq_ignore_ascii_case(email.trim()))).map(|(id, _)| id).collect();
    match found.as_slice() {
        [one] if k.person(one).is_some() => Some(one.clone()),
        _ => None,
    }
}

/// The link offer: what it says and the button that opens it in Magnus.
fn offer_blocks(k: &Kernel, token: &str) -> Value {
    let mut blocks = vec![super::api::section(OFFER)];
    if let Some(u) = k.cfg.server.public_url.as_ref() {
        let url = format!("{}/#/link/slack?code={token}", u.as_str());
        blocks.push(serde_json::json!({ "type": "actions", "elements": [super::api::button("Link your Magnus account", LINK_ACTION, None, Some(&url), Some("primary"))] }));
    }
    Value::Array(blocks)
}

/// Bind `a` to `person`: their earlier Slack account is unlinked, and an
/// account already someone else's is left as it is (None).
pub async fn link(k: &Arc<Kernel>, person: &str, a: Account) -> Result<Option<Binding>> {
    if k.read(|s| s.channels.bound(CHANNEL, &a.account).is_some_and(|b| b.person != person)) {
        return Ok(None);
    }
    let actor = format!("person:{person}");
    let now = Utc::now();
    let mut evs = vec![];
    if let Some(old) = k.read(|s| s.channels.binding_of(person, CHANNEL).cloned()).filter(|old| old.account != a.account) {
        evs.push((actor.as_str(), Ev::Channel(Change::Unlinked { person: person.into(), channel: CHANNEL.into(), account: old.account, by: "replaced".into(), at: now })));
    }
    let linked = Change::Linked { person: person.into(), channel: CHANNEL.into(), account: a.account.clone(), chat: a.chat, name: a.name, at: now };
    evs.push((actor.as_str(), Ev::Channel(linked)));
    k.emit_all(evs).await?;
    Ok(k.read(|s| s.channels.bound(CHANNEL, &a.account).cloned()))
}

/// A DM to Magnus: the person's own chat message, in their Slack
/// conversation, handed to the intake as every channel's is.
async fn direct(k: &Arc<Kernel>, slack: &Slack, install: &Install, e: &Value) -> Result<()> {
    let user = s(e, "/user");
    let Some(b) = who(k, slack, install, user, Offer::Direct).await? else { return Ok(()) };
    let Some(p) = k.person(&b.person) else { return Ok(()) };
    let channel = s(e, "/channel");
    let got = match super::files::fetch(k, &slack.web, install, e).await? {
        Ok(got) => got,
        Err(why) => {
            slack.web.say(&install.bot_token, channel, None, why, None).await?;
            return Ok(());
        }
    };
    let text = super::files::words(s(e, "/text"), &got);
    if let Err(refused) = intake::take(k, CHANNEL, &p, Incoming { text, from_others: false, uploads: got.uploads }).await? {
        slack.web.say(&install.bot_token, channel, None, &refused.words(), None).await?;
    }
    Ok(())
}

async fn on_interaction(k: &Arc<Kernel>, v: &Value) -> Result<()> {
    let Some(slack) = Slack::now(k)? else { return Ok(()) };
    let workspace = [s(v, "/team/id"), s(v, "/user/team_id")].into_iter().find(|w| !w.is_empty()).unwrap_or_default();
    let Some(install) = slack.installs.get(workspace) else { return Ok(()) };
    match s(v, "/type") {
        "block_actions" => press(k, &slack, install, v).await,
        "message_action" if s(v, "/callback_id") == SHORTCUT_CALLBACK => super::mention::handed(k, &slack, install, v).await,
        _ => Ok(()),
    }
}

/// A press of Approve or Reject on an ask in the DM: the account must be
/// the ask's person's, on the message it was sent as; it is then decided
/// as the app decides it.
async fn press(k: &Arc<Kernel>, slack: &Slack, install: &Install, v: &Value) -> Result<()> {
    let Some(a) = v["actions"].as_array().and_then(|a| a.first()) else { return Ok(()) };
    let action_id = s(a, "/action_id");
    let raw_val = s(a, "/value");
    let (item, decision): (&str, &str) = match action_id {
        APPROVE_ACTION => (raw_val, "approve"),
        REJECT_ACTION => (raw_val, "reject"),
        other if other.starts_with("magnus_act_") => {
            let Some((it, act)) = raw_val.split_once('|') else { return Ok(()) };
            (it, act)
        }
        _ => return Ok(()),
    };
    let user = s(v, "/user/id");
    let channel = [s(v, "/container/channel_id"), s(v, "/channel/id")].into_iter().find(|c| !c.is_empty()).unwrap_or_default();
    let message = [s(v, "/container/message_ts"), s(v, "/message/ts")].into_iter().find(|m| !m.is_empty()).unwrap_or_default();
    let trigger_id = s(v, "/trigger_id");
    let cmd_id = (!trigger_id.is_empty()).then(|| format!("slack:{trigger_id}"));
    let token = install.bot_token.as_str();
    let Some(b) = k.read(|s| s.channels.bound(CHANNEL, &account(&install.workspace, user)).cloned()) else {
        return slack.web.whisper(token, channel, user, "This Slack account is not linked to Magnus.", None).await;
    };
    let Some(sent) = turn::may_decide(k, CHANNEL, &b, item, Some((channel, message))) else {
        return slack.web.whisper(token, channel, user, "This is not an ask of yours.", None).await;
    };
    let note = turn::decide_action(k, CHANNEL, &b, item, decision, cmd_id).await?;
    let to = Binding { chat: sent.chat.clone(), ..b };
    deliver::settle_one(k, slack, &to, item, &sent.message).await?;
    // The edited message shows a decision; anything else is said beside it.
    if !matches!(note.as_str(), "Approved." | "Rejected." | "Answered." | "Allowed and saved as standing rule." | "Cancelled scheduled send." | "Sent now.") {
        slack.web.whisper(token, channel, user, &note, None).await?;
    }
    Ok(())
}
