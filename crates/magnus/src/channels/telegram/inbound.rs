//! What arrives from Telegram: `/start <token>` and `/stop`, a person's
//! messages (text, voice notes, photos and files), and button presses on
//! asks. Only private chats are answered; a group gets nothing until groups
//! are built. An account no one linked gets one fixed reply, and nothing runs.

use super::api::{FileRef, Message, Update, User};
use super::{Telegram, CHANNEL};
use crate::channels::intake::{self, Incoming};
use crate::channels::{deliver, turn, Binding, Change};
use crate::events::Ev;
use crate::kernel::Kernel;
use crate::library::Upload;
use crate::voice::HearError;
use anyhow::Result;
use chrono::Utc;
use std::sync::Arc;

/// A button's data for Approve, before the item's id.
pub const APPROVE: &str = "ap:";
/// And for Reject.
pub const REJECT: &str = "rj:";
/// The largest photo or file taken: the most the Bot API lets a bot download.
pub const FILE_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// The one reply to an account no one linked.
pub const NOT_LINKED: &str = "This Telegram account is not linked to Magnus. To link it, open Magnus, go to Settings, Notifications, Telegram, and press Connect.";
pub(super) const LINK_USED: &str = "That link has expired or was already used. Open Magnus and press Connect again for a new one.";
pub(super) const LINKED: &str =
    "Linked. This chat is your Magnus now: write, send a voice note, or send a photo or a file. Approvals that wait on you arrive here too. Send /stop to unlink.";
const ALREADY_SOMEONES: &str = "This Telegram account is linked to another Magnus account. Send /stop to unlink it first, then open a new link.";
const UNLINKED: &str = "Unlinked. Messages here no longer reach Magnus.";
const TOO_BIG: &str = "That file is too large to take here: the most is 20 MB. Send it through the Magnus app.";
const NOT_FETCHED: &str = "Magnus could not fetch that file from Telegram. Try again, or send it through the Magnus app.";

pub async fn handle(k: &Arc<Kernel>, tg: &Telegram, u: &Update) -> Result<()> {
    if let Some(q) = &u.callback_query {
        return button(k, tg, q).await;
    }
    let Some(m) = &u.message else { return Ok(()) };
    let Some(from) = m.from.as_ref().filter(|f| !f.is_bot) else { return Ok(()) };
    if m.chat.kind != "private" {
        return Ok(());
    }
    let chat = m.chat.id.to_string();
    let text = m.text.as_deref().unwrap_or_default().trim();
    if let Some(rest) = command(text, "start") {
        return start(k, tg, from, &chat, rest).await;
    }
    if command(text, "stop").is_some() {
        return stop(k, tg, from, &chat).await;
    }
    let Some(b) = k.read(|s| s.channels.bound(CHANNEL, &from.id.to_string()).cloned()) else {
        tg.bot.send(&chat, NOT_LINKED, &[]).await?;
        return Ok(());
    };
    said(k, tg, &b, m).await
}

/// The rest of `/name` (or `/name@bot`) when `text` is that command.
fn command<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.strip_prefix('/')?.strip_prefix(name)?;
    let rest = match rest.strip_prefix('@') {
        Some(r) => r.split_once(char::is_whitespace).map_or("", |(_, r)| r),
        None if rest.is_empty() || rest.starts_with(char::is_whitespace) => rest,
        None => return None,
    };
    Some(rest.trim())
}

/// `/start <token>`: the account becomes the person's who made the link.
async fn start(k: &Arc<Kernel>, tg: &Telegram, from: &User, chat: &str, token: &str) -> Result<()> {
    let account = from.id.to_string();
    let current = k.read(|s| s.channels.bound(CHANNEL, &account).cloned());
    if token.is_empty() {
        tg.bot.send(chat, if current.is_some() { LINKED } else { NOT_LINKED }, &[]).await?;
        return Ok(());
    }
    let Some(person) = k
        .channel_links
        .take(token, CHANNEL, Utc::now())
        .and_then(|h| match h {
            crate::channels::Holder::Person(p) => Some(p),
            crate::channels::Holder::Account(_) => None,
        })
        .filter(|p| k.person(p).is_some())
    else {
        tg.bot.send(chat, LINK_USED, &[]).await?;
        return Ok(());
    };
    if let Some(c) = &current {
        tg.bot.send(chat, if c.person == person { LINKED } else { ALREADY_SOMEONES }, &[]).await?;
        return Ok(());
    }
    let actor = format!("person:{person}");
    let now = Utc::now();
    let mut evs = vec![];
    // A person has one account here: a new one replaces the old.
    if let Some(old) = k.read(|s| s.channels.binding_of(&person, CHANNEL).cloned()) {
        evs.push((actor.as_str(), Ev::Channel(Change::Unlinked { person: person.clone(), channel: CHANNEL.into(), account: old.account, by: "replaced".into(), at: now })));
    }
    let linked = Change::Linked { person: person.clone(), channel: CHANNEL.into(), account, chat: chat.into(), name: from.username.clone(), at: now };
    evs.push((actor.as_str(), Ev::Channel(linked)));
    k.emit_all(evs).await?;
    tg.bot.send(chat, LINKED, &[]).await?;
    Ok(())
}

/// `/stop`: the account is no one's any more.
async fn stop(k: &Arc<Kernel>, tg: &Telegram, from: &User, chat: &str) -> Result<()> {
    let Some(b) = k.read(|s| s.channels.bound(CHANNEL, &from.id.to_string()).cloned()) else {
        tg.bot.send(chat, NOT_LINKED, &[]).await?;
        return Ok(());
    };
    let c = Change::Unlinked { person: b.person.clone(), channel: CHANNEL.into(), account: b.account, by: "channel".into(), at: Utc::now() };
    k.emit(&format!("person:{}", b.person), Ev::Channel(c)).await?;
    tg.bot.send(chat, UNLINKED, &[]).await?;
    Ok(())
}

/// What the linked person said: their message in their Telegram
/// conversation, handed to the intake as every channel's is.
async fn said(k: &Arc<Kernel>, tg: &Telegram, b: &Binding, m: &Message) -> Result<()> {
    let Some(p) = k.person(&b.person) else {
        tg.bot.send(&b.chat, NOT_LINKED, &[]).await?;
        return Ok(());
    };
    let mut text = m.text.clone().or_else(|| m.caption.clone()).unwrap_or_default().trim().to_string();
    if let Some(voice) = m.voice.as_ref().or(m.audio.as_ref()) {
        match heard(k, tg, voice).await {
            Ok(t) => text = if text.is_empty() { t } else { format!("{text}\n\n{t}") },
            Err(e) => {
                tracing::info!("telegram: a voice note was not heard: {e}");
                tg.bot.send(&b.chat, intake::unheard(&e), &[]).await?;
                return Ok(());
            }
        }
    }
    let mut uploads = vec![];
    if let Some((file, name, media_type)) = attached(m) {
        if file.file_size.is_some_and(|n| n > FILE_MAX_BYTES) {
            tg.bot.send(&b.chat, TOO_BIG, &[]).await?;
            return Ok(());
        }
        match tg.bot.download(&file, FILE_MAX_BYTES).await {
            Ok(bytes) => uploads.push(Upload { name, media_type, bytes }),
            Err(e) => {
                tracing::info!("telegram: a file was not fetched: {e:#}");
                tg.bot.send(&b.chat, NOT_FETCHED, &[]).await?;
                return Ok(());
            }
        }
    }
    // A forward is someone else's words, which the person passes on: the
    // turn reads it as theirs to look at, not as what they ask.
    let from_others = m.forward_origin.is_some();
    if from_others {
        text = format!("I forwarded this message from someone else:\n\n{text}");
    }
    if let Err(refused) = intake::take(k, CHANNEL, &p, Incoming { text, from_others, uploads }).await? {
        tg.bot.send(&b.chat, &refused.words(), &[]).await?;
    }
    Ok(())
}

/// The voice note as text, heard as every channel hears one.
async fn heard(k: &Kernel, tg: &Telegram, voice: &FileRef) -> std::result::Result<String, HearError> {
    if k.cfg.voice.is_none() {
        return Err(HearError::Off);
    }
    if voice.file_size.is_some_and(|n| n > crate::voice::AUDIO_MAX_BYTES as u64) {
        return Err(HearError::TooLong);
    }
    let audio = tg.bot.download(voice, crate::voice::AUDIO_MAX_BYTES as u64).await.map_err(HearError::Failed)?;
    intake::hear(k, audio).await
}

/// The photo (its largest size) or document a message carries, with the
/// name and type it is kept under.
fn attached(m: &Message) -> Option<(FileRef, String, String)> {
    if let Some(d) = &m.document {
        let name = d.file_name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "file".into());
        return Some((d.clone(), name, d.mime_type.clone().unwrap_or_else(|| "application/octet-stream".into())));
    }
    let photo = m.photo.as_ref()?.iter().rev().find(|p| p.file_size.is_none_or(|n| n <= FILE_MAX_BYTES))?;
    Some((photo.clone(), "photo.jpg".into(), "image/jpeg".into()))
}

/// A press of Approve or Reject: the account must be the ask's person's
/// and the ask still open; it is then decided as the app decides it.
async fn button(k: &Arc<Kernel>, tg: &Telegram, q: &super::api::CallbackQuery) -> Result<()> {
    let data = q.data.as_deref().unwrap_or_default();
    let parsed: Option<(String, &str)> = if let Some(i) = data.strip_prefix(APPROVE) {
        Some(("approve".into(), i))
    } else if let Some(i) = data.strip_prefix(REJECT) {
        Some(("reject".into(), i))
    } else if let Some(i) = data.strip_prefix("pw:") {
        Some(("always".into(), i))
    } else if let Some(i) = data.strip_prefix("pa:") {
        Some(("answer".into(), i))
    } else if let Some(i) = data.strip_prefix("pd:") {
        Some(("decline".into(), i))
    } else if let Some(rest) = data.strip_prefix("gc:") {
        rest.split_once(':').map(|(rev, i)| (format!("grace_cancel:{rev}"), i))
    } else if let Some(rest) = data.strip_prefix("gs:") {
        rest.split_once(':').map(|(rev, i)| (format!("grace_send_now:{rev}"), i))
    } else if let Some(rest) = data.strip_prefix("op:") {
        rest.split_once(':').map(|(idx, i)| (format!("opt:{idx}"), i))
    } else {
        None
    };
    let Some((decision, item)) = parsed else {
        return tg.bot.answer(&q.id, "This button does nothing here.").await;
    };
    let Some(b) = k.read(|s| s.channels.bound(CHANNEL, &q.from.id.to_string()).cloned()) else {
        return tg.bot.answer(&q.id, "This Telegram account is not linked to Magnus.").await;
    };
    let here = q.message.as_ref().map(|m| (m.chat.id.to_string(), m.message_id.to_string()));
    let Some(sent) = turn::may_decide(k, CHANNEL, &b, item, here.as_ref().map(|(c, m)| (c.as_str(), m.as_str()))) else {
        return tg.bot.answer(&q.id, "This is not an ask of yours.").await;
    };
    let cmd_id = (!q.id.is_empty()).then(|| format!("telegram:{}", q.id));
    let note = turn::decide_action(k, CHANNEL, &b, item, &decision, cmd_id).await?;
    tg.bot.answer(&q.id, &note).await?;
    // The message shows the outcome now, if there is one.
    let to = Binding { chat: sent.chat.clone(), ..b };
    deliver::settle_one(k, tg, &to, item, &sent.message).await
}
