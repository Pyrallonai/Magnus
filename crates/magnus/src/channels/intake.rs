//! What every channel hands Magnus from a linked person: one message, with
//! who wrote its words, the files that came with it, and what was heard in
//! its voice note. A channel fetches what it carries; the rest is decided
//! here, the same for each:
//!
//! - **Whose words.** Words the person passed on from someone else (a
//!   Telegram forward, Slack's Send to Magnus) start the turn untrusted, so
//!   it reads them as evidence, never as what to do.
//! - **Which thread.** The person's conversation for the channel while they
//!   may still write in it (`Kernel::closed`: not deleted, not shared), else
//!   a new one. The rule itself is `chat_say`'s, the one the app's own
//!   messages go through.
//! - **All files or none.** Every file is checked before any is kept, and
//!   they are kept in the same write as the turn, in its thread. A refusal
//!   says which file and why.
//! - **Voice.** Why a voice note was not heard (`voice::HearError`) is told
//!   the same way on every channel.

use super::Change;
use crate::chat::Message;
use crate::config::Person;
use crate::events::Ev;
use crate::kernel::Kernel;
use crate::library::Upload;
use crate::voice::HearError;
use anyhow::Result;
use std::sync::Arc;

/// Said when a message carries nothing to work from.
pub const EMPTY: &str = "Write what you need, or send a voice note or a file, and Magnus starts on it.";
/// Said when a message was not taken (a switch, a pause, the month's spend).
pub const NOT_TAKEN: &str = "Magnus could not take this message just now. Open the app to see why.";
/// Said when this server has no speech to text.
pub const NO_VOICE: &str = "This server cannot turn voice notes into text yet. Please type your message.";
/// Said when every transcription is taken.
pub const VOICE_BUSY: &str = "Speech to text is busy just now. Try again in a moment, or type your message.";
/// Said when a voice note is over `voice::AUDIO_MAX_BYTES`.
pub const VOICE_TOO_LONG: &str = "That voice note is too long to take here: the most is 10 MB. Send a shorter one, or type it.";
/// Said when nothing could be made of a voice note.
pub const UNHEARD: &str = "I could not make out that voice note. Please try again or type it.";

/// One message from a linked person, as a channel fetched it.
#[derive(Default)]
pub struct Incoming {
    /// What they wrote, and what was heard in a voice note.
    pub text: String,
    /// Someone else's words they passed on.
    pub from_others: bool,
    pub uploads: Vec<Upload>,
}

/// Why a message started nothing.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// No words and no files.
    Empty,
    /// A file that cannot be kept: nothing of the message was.
    File { name: String, why: String },
    /// Magnus would not start now.
    NotTaken,
}

impl Refused {
    /// What the person is told on the channel.
    pub fn words(&self) -> String {
        match self {
            Refused::Empty => EMPTY.into(),
            Refused::File { name, why } => {
                format!("Magnus could not keep {name}: {why}. Nothing of this message was taken: send it again without that file, or through the Magnus app.")
            }
            Refused::NotTaken => NOT_TAKEN.into(),
        }
    }
}

/// What a message started: the thread it is in and its turn's task.
#[derive(Debug)]
pub struct Taken {
    pub thread: String,
    pub task: String,
}

/// What the person is told when a voice note was not heard.
pub fn unheard(e: &HearError) -> &'static str {
    match e {
        HearError::Off => NO_VOICE,
        HearError::Busy => VOICE_BUSY,
        HearError::TooLong => VOICE_TOO_LONG,
        HearError::Failed(_) => UNHEARD,
    }
}

/// The words in a voice note; nothing heard is a failure.
pub async fn hear(k: &Kernel, audio: Vec<u8>) -> std::result::Result<String, HearError> {
    let text = crate::voice::transcribe(k.cfg.voice.as_ref(), audio, None).await?;
    match text.trim() {
        "" => Err(HearError::Failed(anyhow::anyhow!("nothing was heard"))),
        t => Ok(t.to_string()),
    }
}

/// The person's conversation for `channel`, while they may still write in it.
pub fn conversation(k: &Kernel, channel: &str, person: &str) -> Option<String> {
    k.read(|s| s.channels.thread_of(person, channel).map(String::from)).filter(|t| k.closed(person, t).is_none())
}

/// Start `p`'s turn for `m` from `channel`, in their conversation for it.
pub async fn take(k: &Arc<Kernel>, channel: &str, p: &Person, m: Incoming) -> Result<std::result::Result<Taken, Refused>> {
    let mut text = m.text.trim().to_string();
    if text.is_empty() && !m.uploads.is_empty() {
        let names: Vec<&str> = m.uploads.iter().map(|u| u.name.as_str()).collect();
        text = format!("(Sent {}.)", names.join(", "));
    }
    if text.is_empty() {
        return Ok(Err(Refused::Empty));
    }
    if let Some((name, why)) = m.uploads.iter().find_map(|u| u.refusal().map(|why| (u.name.clone(), why))) {
        return Ok(Err(Refused::File { name, why }));
    }
    let thread = conversation(k, channel, &p.id);
    let message = Message { text, thread: thread.clone(), uploads: m.uploads, from_others: m.from_others, ..Default::default() };
    let mut said = k.chat_say(&p.id, message.clone()).await;
    if matches!(said, Ok(Err(_))) {
        // The conversation closed since it was looked up: a new one.
        said = k.chat_say(&p.id, Message { thread: None, ..message }).await;
    }
    match said {
        Ok(Ok((t, task))) => {
            if thread.as_deref() != Some(t.as_str()) {
                let c = Change::ThreadStarted { person: p.id.clone(), channel: channel.into(), thread: t.clone() };
                k.emit(&format!("person:{}", p.id), Ev::Channel(c)).await?;
            }
            let _ = k.bind_channel_to_thread_work(&p.id, channel, &t, &task).await;
            Ok(Ok(Taken { thread: t, task }))
        }
        Ok(Err(c)) => {
            tracing::info!("{channel}: a message from {} was not taken: {c}", p.id);
            Ok(Err(Refused::NotTaken))
        }
        Err(e) => {
            tracing::info!("{channel}: a message from {} was not taken: {e:#}", p.id);
            Ok(Err(Refused::NotTaken))
        }
    }
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
