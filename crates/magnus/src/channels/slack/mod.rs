//! Magnus in Slack: one Slack app with its own bot user, which people DM
//! or @mention, as Claude's Slack app works
//! (`decisions/2026-11-28-slack-channel.md`). The person-level Slack
//! connector stays a tool that acts as the person; this is a way to reach
//! Magnus.
//!
//! - **Installing**: an admin presses Add to Slack (`install`); Slack's
//!   OAuth v2 gives the workspace's bot token, which goes into the vault
//!   under `slack_bot_<workspace>`.
//! - **Arriving**: the Events API and interactivity post to the server's
//!   public address (`events`). Each request is checked against the signing
//!   secret and refused when older than `REQUEST_MAX_AGE_SECS`; Slack is
//!   answered at once and the work is done after. With `socket_mode` the
//!   same events come over a connection Magnus opens to Slack with the
//!   app-level token (`socket`), so the server needs no public address, and
//!   nothing is taken at the public paths.
//! - **Who is asking**: a Slack user is bound to the person with the same
//!   email Slack has confirmed, else they are sent a one-time link to claim
//!   in the app (`inbound::who`). Never by display name.
//! - **A DM** is the person's own Magnus, in their "Slack" conversation;
//!   needs-you items and approvals arrive there (`deliver`, as on Telegram).
//!   Files sent there become the person's files, and a voice clip is
//!   heard as text (`files`).
//! - **An @mention** is answered in its thread by the asker's own Magnus,
//!   from that thread alone and never from their private mail or facts
//!   (`mention`).
//! - **Send to Magnus** (a message shortcut) hands a message and its thread
//!   to the person's Magnus as a new task.
//! - **A report channel**, one per workspace, an admin picks from the
//!   channels Magnus is in; a person's work posts there with the
//!   `slack_report` tool, which passes the boundary as any send does
//!   (`report`).
//!
//! The `[slack_bot]` section turns it on:
//!
//! ```toml
//! [slack_bot]
//! enabled = true
//! socket_mode = true   # optional: Slack's events over a connection Magnus opens
//! ```

pub mod api;
pub mod events;
pub mod files;
pub mod inbound;
pub mod install;
pub mod linking;
pub mod mention;
pub mod report;
pub mod socket;
pub mod verify;

use super::{Ask, Binding, Outbound};
use crate::kernel::Kernel;
use api::{Install, Web};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The channel's id in events and routes.
pub const CHANNEL: &str = "slack";
/// The vault entry holding the Slack app's signing secret.
pub const SIGNING_SECRET: &str = "slack_signing_secret";
/// The vault entry holding the app-level token Socket Mode connects with
/// (`xapp-`, scope `connections:write`).
pub const APP_TOKEN: &str = "slack_app_token";
/// The vault entry of a workspace's install is this and its id.
pub const INSTALL_SECRET_PREFIX: &str = "slack_bot_";
/// The registration whose client the app installs with (`catalog/registrations.toml`).
pub const REGISTRATION: &str = "slack";
/// What the bot may do in a workspace. The thread history scopes let it read
/// the thread it was mentioned in; `commands` carries the message shortcut.
/// `files:read` fetches a file sent to Magnus in a DM; `channels:read` and
/// `groups:read` list the channels it is in, for Admin to pick the report
/// channel (`report`).
pub const BOT_SCOPES: &str =
    "app_mentions:read,chat:write,im:history,im:write,users:read,users:read.email,channels:history,groups:history,mpim:history,commands,files:read,channels:read,groups:read";
/// The bot events the app subscribes to.
pub const BOT_EVENTS: [&str; 3] = ["app_mention", "message.im", "app_uninstalled"];
/// The paths Slack posts to, and where its install comes back.
pub const EVENTS_PATH: &str = "/slack/events";
pub const INTERACTIVITY_PATH: &str = "/slack/interactivity";
pub const INSTALL_RETURN_PATH: &str = "/oauth/slack/install";
/// Requests from Slack and browsers without a paired device: each checks
/// itself (a signature, or a one-time state).
pub const PUBLIC_PATHS: [(&str, &str); 3] = [("POST", EVENTS_PATH), ("POST", INTERACTIVITY_PATH), ("GET", INSTALL_RETURN_PATH)];
/// The Block Kit action ids of the buttons Magnus sends.
pub const APPROVE_ACTION: &str = "magnus_approve";
pub const REJECT_ACTION: &str = "magnus_reject";
pub const OPEN_ACTION: &str = "magnus_open";
pub const LINK_ACTION: &str = "magnus_link";
/// The message shortcut's callback id, as the app's settings name it.
pub const SHORTCUT_CALLBACK: &str = "send_to_magnus";

fn default_api() -> String {
    "https://slack.com/api".into()
}

fn default_authorize() -> String {
    "https://slack.com/oauth/v2/authorize".into()
}

/// `[slack_bot]`: whether Magnus's Slack app is on, and Slack's addresses
/// (a test names its own).
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    /// Slack's events and presses come over a connection Magnus opens, not
    /// to the public address (`socket`).
    #[serde(default)]
    pub socket_mode: bool,
    #[serde(default = "default_api")]
    pub api_url: String,
    #[serde(default = "default_authorize")]
    pub authorize_url: String,
}

impl Settings {
    /// Refuse an address that is neither https nor this machine's own.
    pub fn check(&self) -> anyhow::Result<()> {
        for (name, value) in [("api_url", &self.api_url), ("authorize_url", &self.authorize_url)] {
            let u = url::Url::parse(value).map_err(|e| anyhow::anyhow!("[slack_bot] {name} {value:?} is not an address: {e}"))?;
            let local = u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
            anyhow::ensure!(u.scheme() == "https" || local, "[slack_bot] {name} must start with https://");
        }
        Ok(())
    }
}

/// The settings, when Magnus's Slack app is on.
pub fn settings(k: &Kernel) -> Option<&Settings> {
    k.cfg.slack_bot.as_ref().filter(|s| s.enabled)
}

/// The signing secret from the vault, when it is there.
pub fn signing_secret(k: &Kernel) -> Option<String> {
    k.vault.get(SIGNING_SECRET).ok().flatten().map(|s| s.expose().trim().to_string()).filter(|s| !s.is_empty())
}

/// The app-level token from the vault, when it is there.
pub fn app_token(k: &Kernel) -> Option<String> {
    k.vault.get(APP_TOKEN).ok().flatten().map(|s| s.expose().trim().to_string()).filter(|s| !s.is_empty())
}

/// Whether Magnus can take what Slack sends: in Socket Mode with the
/// app-level token, else with the signing secret that checks each post.
pub fn can_hear(k: &Kernel) -> bool {
    match settings(k) {
        Some(s) if s.socket_mode => app_token(k).is_some(),
        Some(_) => signing_secret(k).is_some(),
        None => false,
    }
}

/// A workspace's install from the vault.
pub fn install_of(k: &Kernel, workspace: &str) -> Option<Install> {
    let raw = k.vault.get(&format!("{INSTALL_SECRET_PREFIX}{workspace}")).ok().flatten()?;
    serde_json::from_str(raw.expose()).ok()
}

/// Whether people can reach Magnus in Slack: it is on, it can take what
/// Slack sends, and it is in at least one workspace.
pub fn available(k: &Kernel) -> bool {
    can_hear(k) && !k.read(|s| s.channels.installs(CHANNEL)).is_empty()
}

/// An account's id on this channel: Slack's user ids are a workspace's.
pub fn account(workspace: &str, user: &str) -> String {
    format!("{workspace}:{user}")
}

/// The workspace and user of an account.
pub fn split(account: &str) -> Option<(&str, &str)> {
    account.split_once(':')
}

/// What the server holds in memory for Slack: events taken lately, and
/// installs an admin started.
#[derive(Default)]
pub struct Pending {
    pub taken: verify::Taken,
    pub installs: install::Started,
}

/// The channel with each workspace it is in.
pub struct Slack {
    pub web: Web,
    pub installs: BTreeMap<String, Install>,
}

impl Slack {
    /// The channel as it is now: None while it is off.
    pub fn now(k: &Kernel) -> anyhow::Result<Option<Slack>> {
        let Some(settings) = settings(k) else { return Ok(None) };
        let installs = k.read(|s| s.channels.installs(CHANNEL)).into_iter().filter_map(|(w, _)| install_of(k, &w).map(|i| (w, i))).collect();
        Ok(Some(Slack { web: Web::new(&settings.api_url)?, installs }))
    }

    /// The bot token for the workspace an account is in.
    pub fn token_for(&self, account: &str) -> anyhow::Result<&str> {
        let (workspace, _) = split(account).ok_or_else(|| anyhow::anyhow!("not a Slack account: {account}"))?;
        self.installs.get(workspace).map(|i| i.bot_token.as_str()).ok_or_else(|| anyhow::anyhow!("Magnus is not in Slack workspace {workspace}"))
    }
}

/// An ask's blocks: its words, rich interactive decision buttons (preserving
/// `APPROVE_ACTION` / `REJECT_ACTION` for standard approve/reject), and the
/// app's own page for changing or inspecting it.
pub fn ask_blocks(ask: &Ask) -> Value {
    let mut buttons = vec![];
    if !ask.actions.is_empty() {
        for (idx, act) in ask.actions.iter().enumerate() {
            let style = match act.style {
                "primary" => Some("primary"),
                "danger" => Some("danger"),
                _ => None,
            };
            match act.action.as_str() {
                "approve" => buttons.push(api::button(&act.label, APPROVE_ACTION, Some(&ask.item), None, style)),
                "reject" => buttons.push(api::button(&act.label, REJECT_ACTION, Some(&ask.item), None, style)),
                other => {
                    let action_id = format!("magnus_act_{idx}");
                    let val = format!("{}|{other}", ask.item);
                    buttons.push(api::button(&act.label, &action_id, Some(&val), None, style));
                }
            }
        }
    } else if ask.decide {
        buttons.push(api::button("Approve", APPROVE_ACTION, Some(&ask.item), None, Some("primary")));
        buttons.push(api::button("Reject", REJECT_ACTION, Some(&ask.item), None, Some("danger")));
    }
    if let Some(u) = &ask.open_url {
        buttons.push(api::button(if ask.decide { "Change" } else { "Open in Magnus" }, OPEN_ACTION, None, Some(u), None));
    }
    let mut blocks = vec![api::section(&ask.text)];
    if !buttons.is_empty() {
        blocks.push(json!({ "type": "actions", "elements": buttons }));
    }
    Value::Array(blocks)
}

#[async_trait::async_trait]
impl Outbound for Slack {
    fn id(&self) -> &'static str {
        CHANNEL
    }

    fn pieces(&self, text: &str) -> Vec<String> {
        super::telegram::api::pieces(text, api::SECTION_MAX_CHARS)
    }

    async fn say(&self, to: &Binding, thread: Option<&str>, piece: &str) -> anyhow::Result<()> {
        let token = self.token_for(&to.account)?;
        self.web.say(token, &to.chat, thread, piece, None).await.map(|_| ())
    }

    async fn ask(&self, to: &Binding, ask: &Ask) -> anyhow::Result<String> {
        let token = self.token_for(&to.account)?;
        self.web.say(token, &to.chat, None, &ask.text, Some(ask_blocks(ask))).await
    }

    fn origin_target(&self, b: &Binding, origin: &crate::open_work::ChannelOrigin) -> Option<(Binding, Option<String>)> {
        let ws = origin.workspace.as_deref()?;
        self.installs.get(ws)?;
        let chat = origin.chat.as_ref()?;
        let user = split(&b.account).map_or("", |(_, u)| u);
        Some((Binding { chat: chat.clone(), account: account(ws, user), ..b.clone() }, origin.thread.clone()))
    }

    async fn settle(&self, to: &Binding, message: &str, outcome: &str) -> anyhow::Result<()> {
        let token = self.token_for(&to.account)?;
        self.web.update(token, &to.chat, message, outcome).await
    }
}

#[async_trait::async_trait]
impl super::driver::ChannelDriver for Slack {
    fn descriptor(&self) -> super::driver::ChannelDescriptor {
        super::driver::ChannelDescriptor {
            id: CHANNEL,
            title: "Slack",
            capabilities: super::driver::ChannelCapabilities { interactive_approvals: true, threads: true, attachments: true, voice_notes: true, direct_link: true },
        }
    }
}

/// Slack's routes: where it posts, Admin's install, and linking from the app.
pub fn router() -> axum::Router<Arc<Kernel>> {
    events::router().merge(install::router()).merge(linking::router()).merge(report::router())
}

/// What goes out, while `[slack_bot]` is on: replies and asks in each
/// linked person's DM, and the answers to mentions. In Socket Mode, the
/// connection that brings what Slack sends.
pub fn schedule(k: Arc<Kernel>) {
    let Some(s) = settings(&k) else { return };
    if s.socket_mode {
        tokio::spawn(socket::run(k.clone()));
    }
    tokio::spawn(async move {
        let mut seen = super::deliver::Seen::default();
        let mut tick = tokio::time::interval(super::deliver::DELIVER_EVERY_SECS);
        loop {
            tick.tick().await;
            match Slack::now(&k) {
                Ok(Some(slack)) if !slack.installs.is_empty() => {
                    let now = chrono::Utc::now();
                    super::deliver::sweep(&k, &slack, &mut seen, now).await;
                    mention::sweep(&k, &slack, now).await;
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("slack: {e:#}"),
            }
        }
    });
}

#[cfg(test)]
#[path = "slack_tests.rs"]
mod tests;
