//! Channels: other places a person reaches their own Magnus (Telegram
//! first, Slack next; `decisions/2026-11-28-telegram-channel.md`). A
//! channel's job is to let people answer where they already are: a message
//! from a linked account is that person talking to their Magnus, and the
//! asks waiting on them arrive there with buttons.
//!
//! The core is the same for every channel:
//! - **One identity table** (`Ledger`): each external account is bound to
//!   exactly one person, by a one-time link the person made in the app
//!   (`Links`), and a person has at most one account per channel. The run's
//!   principal comes from that table, and nothing else decides it.
//! - **One conversation** per person per channel, made on first use and
//!   titled with the channel's name; what Magnus says in it goes back out
//!   (`deliver`).
//! - **The same answers**: a button press resolves an ask through
//!   `Kernel::respond`, as the app's Approve does, and records the channel
//!   beside it (`Change::Answered`).
//!
//! A channel implements `Outbound` (say, ask, settle), and what it sends
//! goes through the `outbox`; what arrives goes through the `intake`.

pub mod decide_link;
pub mod deliver;
pub mod driver;
pub mod email_cc;
pub mod intake;
pub mod msteams;
pub mod outbox;
pub mod routes;
pub mod slack;
pub mod telegram;
pub mod turn;
pub mod whatsapp;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

/// How long a link the person made in the app may be used.
pub const LINK_TOKEN_MINUTES: i64 = 10;
/// Random bytes in a link's token (Telegram's start parameter takes at most
/// 64 characters of `A-Z a-z 0-9 _ -`; this is 32 in base64url).
const LINK_TOKEN_BYTES: usize = 24;

/// One change to the channel table, the conversations channels write in,
/// and what was sent out on them. Kinds are only ever added.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// `account` on `channel` is `person`'s from now: a message from it is
    /// theirs, and `chat` is where Magnus answers. `name` is how the
    /// channel shows the account (a Telegram @username), for the app.
    Linked { person: String, channel: String, account: String, chat: String, name: Option<String>, at: DateTime<Utc> },
    /// The account is no one's any more: unlinked in the app (`by` "app"),
    /// from the channel (`/stop`, "channel"), or by a new link of the same
    /// person or account ("replaced").
    Unlinked { person: String, channel: String, account: String, by: String, at: DateTime<Utc> },
    /// The person's conversation for the channel, made on their first
    /// message there (again if they deleted the last one).
    ThreadStarted { person: String, channel: String, thread: String },
    /// The channel's updates up to `next` are taken: a restart asks from
    /// there, so no message is run twice.
    Polled { channel: String, next: i64 },
    /// An entry of the person's channel conversation was sent out.
    Delivered { person: String, channel: String, entry: String },
    /// An ask was put to the person on the channel, as message `message`
    /// in `chat`.
    AskSent { person: String, channel: String, item: String, chat: String, message: String },
    /// The person decided an ask on the channel (the decision itself is the
    /// item's `ItemResolved`, written by the same code the app's goes through).
    Answered { person: String, channel: String, item: String, decision: String },
    /// The ask's message on the channel shows how it was decided.
    AskSettled { person: String, channel: String, item: String },
    /// The channel's app was added to `workspace` (Slack's install), by
    /// `by`; its token is in the vault.
    Installed { channel: String, workspace: String, name: String, by: String, at: DateTime<Utc> },
    /// The app was taken out of `workspace`: by a person in Admin, or by
    /// the channel ("channel", when Slack says it was removed).
    Uninstalled { channel: String, workspace: String, by: String, at: DateTime<Utc> },
    /// `person` asked Magnus in a place other people read (a Slack thread):
    /// `task`'s answer goes back to `chat`, in `thread`, if it is fit for
    /// them.
    Asked { person: String, channel: String, task: String, workspace: String, chat: String, thread: String },
    /// `task`'s answer went back where it was asked (`posted`), or to the
    /// person alone, for `why`.
    Replied { person: String, channel: String, task: String, posted: bool, why: Option<String> },
    /// An admin chose the conversation in `workspace` where reports are
    /// posted for everyone there (`chat`, shown as `name`), or cleared it
    /// (`chat` None). Taking the app out of the workspace clears it too.
    ReportChannel { channel: String, workspace: String, chat: Option<String>, name: Option<String>, by: String, at: DateTime<Utc> },
    /// Piece `piece` (from 0) of message `key` went out (`outbox`).
    PieceSent { person: String, channel: String, key: String, piece: usize },
    /// Sending message `key` failed, for `why`: it is tried again later.
    SendFailed { person: String, channel: String, key: String, why: String, at: DateTime<Utc> },
    /// Message `key` was given up after `outbox::SEND_TRIES_MAX` tries, and
    /// the person was `told` in the app.
    SendGaveUp { person: String, channel: String, key: String, why: String, told: bool, at: DateTime<Utc> },
    /// The outbound checks' verdict on `task`'s answer, taken once: it goes
    /// where it was asked (`post`), or to the person alone for `why`.
    Checked { channel: String, task: String, post: bool, why: Option<String>, scrub_flagged: bool },
}

/// The outbound checks' verdict on an answer to a place other people read.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub post: bool,
    pub why: Option<String>,
    /// The scrubber flagged it: it may hold a credential.
    pub scrub_flagged: bool,
}

/// A workspace's report channel: its id there and its name.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReportChannel {
    pub id: String,
    pub name: String,
}

/// A workspace the channel's app is in.
#[derive(Clone, Debug, PartialEq)]
pub struct Install {
    pub name: String,
    pub by: String,
    pub at: DateTime<Utc>,
}

/// An ask in a place other people read, and whether it was answered.
#[derive(Clone, Debug, PartialEq)]
pub struct AskedIn {
    pub person: String,
    pub channel: String,
    pub workspace: String,
    pub chat: String,
    pub thread: String,
    pub replied: bool,
    /// The checks' verdict on its answer, once taken.
    pub verdict: Option<Verdict>,
}

/// A linked account: who it is, where Magnus answers it, since when.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Binding {
    pub person: String,
    pub channel: String,
    pub account: String,
    pub chat: String,
    pub name: Option<String>,
    pub at: DateTime<Utc>,
}

/// An ask sent on a channel: whose, where, and whether its message shows
/// the outcome yet.
#[derive(Clone, Debug, PartialEq)]
pub struct SentAsk {
    pub person: String,
    pub chat: String,
    pub message: String,
    pub settled: bool,
}

/// The channel table and what was sent on each channel, from the log.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
    /// (channel, account) to its binding.
    accounts: BTreeMap<(String, String), Binding>,
    /// (person, channel) to their account there.
    people: BTreeMap<(String, String), String>,
    /// (person, channel) to their conversation for it.
    threads: BTreeMap<(String, String), String>,
    /// Each channel's next update to take.
    next: BTreeMap<String, i64>,
    /// (person, channel, entry) sent out.
    delivered: BTreeSet<(String, String, String)>,
    /// (channel, item) to the ask's message.
    asks: BTreeMap<(String, String), SentAsk>,
    /// (channel, item) to the decision taken there.
    answered: BTreeMap<(String, String), String>,
    /// (channel, workspace) to the app's install there.
    installs: BTreeMap<(String, String), Install>,
    /// Task to the place it was asked in.
    asked: BTreeMap<String, AskedIn>,
    /// (channel, workspace) to where reports are posted there.
    reports: BTreeMap<(String, String), ReportChannel>,
    /// How far each message going out got.
    pub(crate) outbox: outbox::Book,
}

/// Their accounts, conversations and what was sent to them go with them.
impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        let mine = |p: &String| who.is(p);
        self.accounts.retain(|_, b| !mine(&b.person));
        self.people.retain(|(p, _), _| !mine(p));
        self.threads.retain(|(p, _), _| !mine(p));
        self.delivered.retain(|(p, _, _)| !mine(p));
        self.asks.retain(|(_, i), a| !mine(&a.person) && !who.items.contains(i));
        self.answered.retain(|(_, i), _| !who.items.contains(i));
        self.asked.retain(|_, a| !mine(&a.person));
        self.outbox.forget(who);
        for i in self.installs.values_mut().filter(|i| mine(&i.by)) {
            i.by = String::new();
        }
    }
}

impl Ledger {
    pub fn apply(&mut self, c: &Change) {
        match c {
            Change::Linked { person, channel, account, chat, name, at } => {
                let b = Binding { person: person.clone(), channel: channel.clone(), account: account.clone(), chat: chat.clone(), name: name.clone(), at: *at };
                self.accounts.insert((channel.clone(), account.clone()), b);
                self.people.insert((person.clone(), channel.clone()), account.clone());
            }
            Change::Unlinked { person, channel, account, .. } => {
                if self.accounts.get(&(channel.clone(), account.clone())).is_some_and(|b| &b.person == person) {
                    self.accounts.remove(&(channel.clone(), account.clone()));
                }
                if self.people.get(&(person.clone(), channel.clone())) == Some(account) {
                    self.people.remove(&(person.clone(), channel.clone()));
                }
            }
            Change::ThreadStarted { person, channel, thread } => {
                self.threads.insert((person.clone(), channel.clone()), thread.clone());
            }
            Change::Polled { channel, next } => {
                let n = self.next.entry(channel.clone()).or_insert(*next);
                *n = (*n).max(*next);
            }
            Change::Delivered { person, channel, entry } => {
                self.delivered.insert((person.clone(), channel.clone(), entry.clone()));
            }
            Change::AskSent { person, channel, item, chat, message } => {
                let a = SentAsk { person: person.clone(), chat: chat.clone(), message: message.clone(), settled: false };
                self.asks.insert((channel.clone(), item.clone()), a);
            }
            Change::Answered { channel, item, decision, .. } => {
                self.answered.insert((channel.clone(), item.clone()), decision.clone());
            }
            Change::AskSettled { channel, item, .. } => {
                if let Some(a) = self.asks.get_mut(&(channel.clone(), item.clone())) {
                    a.settled = true;
                }
            }
            Change::Installed { channel, workspace, name, by, at } => {
                self.installs.insert((channel.clone(), workspace.clone()), Install { name: name.clone(), by: by.clone(), at: *at });
            }
            Change::Uninstalled { channel, workspace, .. } => {
                self.installs.remove(&(channel.clone(), workspace.clone()));
                self.reports.remove(&(channel.clone(), workspace.clone()));
            }
            Change::Asked { person, channel, task, workspace, chat, thread } => {
                let a = AskedIn {
                    person: person.clone(),
                    channel: channel.clone(),
                    workspace: workspace.clone(),
                    chat: chat.clone(),
                    thread: thread.clone(),
                    replied: false,
                    verdict: None,
                };
                self.asked.insert(task.clone(), a);
            }
            Change::Replied { task, .. } => {
                if let Some(a) = self.asked.get_mut(task) {
                    a.replied = true;
                }
            }
            Change::ReportChannel { channel, workspace, chat, name, .. } => {
                let key = (channel.clone(), workspace.clone());
                match chat {
                    Some(id) => self.reports.insert(key, ReportChannel { id: id.clone(), name: name.clone().unwrap_or_else(|| id.clone()) }),
                    None => self.reports.remove(&key),
                };
            }
            Change::PieceSent { .. } | Change::SendFailed { .. } | Change::SendGaveUp { .. } => self.outbox.apply(c),
            Change::Checked { task, post, why, scrub_flagged, .. } => {
                if let Some(a) = self.asked.get_mut(task) {
                    a.verdict = Some(Verdict { post: *post, why: why.clone(), scrub_flagged: *scrub_flagged });
                }
            }
        }
    }

    /// Where reports are posted in a workspace of the channel's app, once an
    /// admin chose it.
    pub fn report_channel(&self, channel: &str, workspace: &str) -> Option<&ReportChannel> {
        self.reports.get(&(channel.to_string(), workspace.to_string()))
    }

    /// Whose an account on a channel is.
    pub fn bound(&self, channel: &str, account: &str) -> Option<&Binding> {
        self.accounts.get(&(channel.to_string(), account.to_string()))
    }

    /// The person's account on a channel.
    pub fn binding_of(&self, person: &str, channel: &str) -> Option<&Binding> {
        let account = self.people.get(&(person.to_string(), channel.to_string()))?;
        self.bound(channel, account)
    }

    /// Every linked account on a channel.
    pub fn bindings(&self, channel: &str) -> Vec<Binding> {
        self.accounts.values().filter(|b| b.channel == channel).cloned().collect()
    }

    /// The person's conversation for a channel, once they wrote there.
    pub fn thread_of(&self, person: &str, channel: &str) -> Option<&str> {
        self.threads.get(&(person.to_string(), channel.to_string())).map(String::as_str)
    }

    /// The channel a conversation belongs to, if it is a channel's.
    pub fn channel_of_thread(&self, thread: &str) -> Option<&str> {
        self.threads.iter().find(|(_, t)| t.as_str() == thread).map(|((_, c), _)| c.as_str())
    }

    /// The channel's next update to take (0: from the start).
    pub fn next_update(&self, channel: &str) -> i64 {
        self.next.get(channel).copied().unwrap_or(0)
    }

    pub fn was_delivered(&self, person: &str, channel: &str, entry: &str) -> bool {
        self.delivered.contains(&(person.to_string(), channel.to_string(), entry.to_string()))
    }

    /// The ask's message on a channel, once sent.
    pub fn ask(&self, channel: &str, item: &str) -> Option<&SentAsk> {
        self.asks.get(&(channel.to_string(), item.to_string()))
    }

    /// The person's asks on a channel whose message does not show the outcome yet.
    pub fn unsettled(&self, person: &str, channel: &str) -> Vec<(String, SentAsk)> {
        self.asks
            .iter()
            .filter(|((c, i), a)| c == channel && a.person == person && !a.settled && !self.outbox.gave_up(person, channel, &outbox::settle_key(i)))
            .map(|((_, i), a)| (i.clone(), a.clone()))
            .collect()
    }

    /// The decision taken on a channel for an item, if it was taken there.
    pub fn answered_on(&self, channel: &str, item: &str) -> Option<&str> {
        self.answered.get(&(channel.to_string(), item.to_string())).map(String::as_str)
    }

    /// The workspaces the channel's app is in, by id.
    pub fn installs(&self, channel: &str) -> Vec<(String, Install)> {
        self.installs.iter().filter(|((c, _), _)| c == channel).map(|((_, w), i)| (w.clone(), i.clone())).collect()
    }

    /// Where `task` was asked, if in a place other people read.
    pub fn asked_in(&self, task: &str) -> Option<&AskedIn> {
        self.asked.get(task)
    }

    /// The asks on a channel whose answer has not gone back yet.
    pub fn waiting(&self, channel: &str) -> Vec<(String, AskedIn)> {
        self.asked.iter().filter(|(_, a)| a.channel == channel && !a.replied).map(|(t, a)| (t.clone(), a.clone())).collect()
    }

    /// Active linked account counts grouped by channel ID.
    pub fn binding_counts_by_channel(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for b in self.accounts.values() {
            *out.entry(b.channel.clone()).or_default() += 1;
        }
        out
    }

    /// Total number of asks decided via an external channel.
    pub fn answered_count(&self) -> usize {
        self.answered.len()
    }
}

/// A conversation's title when it is a channel's: the channel's name.
pub fn thread_title(s: &crate::state::State, thread: &str) -> Option<&'static str> {
    s.channels.channel_of_thread(thread).map(title)
}

/// A channel's name as people read it.
pub fn title(channel: &str) -> &'static str {
    driver::title(channel)
}

/// Who a one-time link is for: a person who made it in the app, to be
/// claimed from the channel, or an account on the channel that was offered
/// it, to be claimed in the app.
#[derive(Clone, Debug, PartialEq)]
pub enum Holder {
    Person(String),
    Account(Account),
}

/// An account on a channel, as a link offered to it carries.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub account: String,
    pub chat: String,
    pub name: Option<String>,
}

/// One open link.
struct Open {
    holder: Holder,
    channel: String,
    until: DateTime<Utc>,
}

/// Maximum one-time channel link tokens held in memory at once.
const MAX_OPEN_LINKS: usize = 2048;

/// The one-time links, in memory only: a link lives minutes, so a restart
/// that forgets one costs a new click.
#[derive(Default)]
pub struct Links {
    open: Mutex<HashMap<String, Open>>,
}

impl Links {
    /// A new link for `holder` on `channel`, used once before `now` plus
    /// `LINK_TOKEN_MINUTES`. The holder's earlier links on the channel stop
    /// working.
    pub fn make(&self, holder: Holder, channel: &str, now: DateTime<Utc>) -> String {
        use base64::Engine;
        let bytes: [u8; LINK_TOKEN_BYTES] = rand::random();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let same = |o: &Open| {
            o.channel == channel
                && match (&o.holder, &holder) {
                    (Holder::Person(a), Holder::Person(b)) => a == b,
                    (Holder::Account(a), Holder::Account(b)) => a.account == b.account,
                    _ => false,
                }
        };
        open.retain(|_, o| !same(o) && o.until > now);
        while open.len() >= MAX_OPEN_LINKS {
            let Some(oldest) = open.iter().min_by_key(|(_, o)| o.until).map(|(k, _)| k.clone()) else { break };
            open.remove(&oldest);
        }
        open.insert(token.clone(), Open { holder, channel: channel.to_string(), until: now + chrono::Duration::minutes(LINK_TOKEN_MINUTES) });
        token
    }

    /// Whose the link is, taking it: it works once, on its own channel, and
    /// only before it expires.
    pub fn take(&self, token: &str, channel: &str, now: DateTime<Utc>) -> Option<Holder> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let o = open.remove(token)?;
        (o.channel == channel && o.until > now).then_some(o.holder)
    }
}

/// One interactive decision button carried on a channel [`Ask`].
#[derive(Clone, Debug, PartialEq)]
pub struct AskButton {
    pub label: String,
    pub action: String,
    pub style: &'static str,
}

/// An ask as a channel puts it: what it says and the choices it offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub item: String,
    pub text: String,
    /// Approve and Reject, for an approval; none for an ask the app answers.
    pub decide: bool,
    /// Rich interactive buttons (grace-window Cancel/Send now, question options, peer_ask Always allow, etc.).
    pub actions: Vec<AskButton>,
    /// The ask in the app, where Change (or answering) is done.
    pub open_url: Option<String>,
    /// Signed one-click action URLs (`GET/POST /v1/channels/decide/{token}`) for non-button channels.
    pub signed_links: Vec<(String, String)>,
}

/// How Magnus reaches a linked account on a channel.
#[async_trait::async_trait]
pub trait Outbound: Send + Sync {
    /// The channel's id, as events and routes name it.
    fn id(&self) -> &'static str;
    /// The pieces `text` goes out in, split as the channel needs.
    fn pieces(&self, text: &str) -> Vec<String>;
    /// Say one piece in the account's chat, or in `thread` there. Only the
    /// outbox calls this, so each piece sent is recorded.
    async fn say(&self, to: &Binding, thread: Option<&str>, piece: &str) -> anyhow::Result<()>;
    /// Put an ask in the account's chat; the message's id there.
    async fn ask(&self, to: &Binding, ask: &Ask) -> anyhow::Result<String>;
    /// Resolve the `(Binding, thread_ts)` target for an objective originating from
    /// a multi-party thread (e.g. Slack `@mention` or Email CC `In-Reply-To`).
    fn origin_target(&self, b: &Binding, origin: &crate::open_work::ChannelOrigin) -> Option<(Binding, Option<String>)> {
        origin.thread.as_ref().filter(|_| origin.chat.is_some()).map(|t| (b.clone(), Some(t.clone())))
    }
    /// Show on an ask's message how it was decided, without its buttons.
    async fn settle(&self, to: &Binding, message: &str, outcome: &str) -> anyhow::Result<()>;
}

/// Start every configured channel.
pub fn schedule(k: std::sync::Arc<crate::kernel::Kernel>) {
    telegram::schedule(k.clone());
    slack::schedule(k.clone());
    email_cc::schedule(k.clone());
    msteams::schedule(k.clone());
    whatsapp::schedule(k);
}

#[cfg(test)]
#[path = "channels_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "stage7_tests.rs"]
mod stage7_tests;
