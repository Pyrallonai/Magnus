//! Telegram, as a channel to Magnus (`decisions/2026-11-28-telegram-channel.md`).
//! One bot per server, made by the owner with BotFather; its token is in
//! the vault as `telegram_bot_token`. The server long-polls Telegram
//! (`getUpdates`), so it needs no inbound port. The `[telegram]` section
//! turns it on and names the bot:
//!
//! ```toml
//! [telegram]
//! enabled = true
//! bot_username = "acme_magnus_bot"
//! ```

pub mod api;
mod inbound;

use super::{Ask, Binding, Outbound};
use crate::kernel::Kernel;
use api::{Bot, Button};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// The channel's id in events and routes.
pub const CHANNEL: &str = "telegram";
/// The vault secret holding the bot's token from BotFather.
pub const TOKEN_SECRET: &str = "telegram_bot_token";
/// How long the poller waits before asking the vault again for a token it lacks.
const TOKEN_RECHECK_SECS: Duration = Duration::from_secs(30);
/// How long the poller waits after Telegram could not be reached.
const POLL_RETRY_SECS: Duration = Duration::from_secs(5);
/// The longest bot username Telegram gives.
const USERNAME_MAX_CHARS: usize = 32;
/// The shortest.
const USERNAME_MIN_CHARS: usize = 5;

fn telegram_api() -> String {
    "https://api.telegram.org".into()
}

/// `[telegram]`: whether the channel is on, and which bot it is.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    /// The bot's username without the @, as BotFather gave it: it ends in "bot".
    pub bot_username: String,
    /// The Bot API's address. Telegram's own unless a test or a proxy on
    /// this machine stands in for it.
    #[serde(default = "telegram_api")]
    pub api_url: String,
}

impl Settings {
    /// Checked as the config loads.
    pub fn check(&self) -> anyhow::Result<()> {
        let u = self.bot_username.trim_start_matches('@');
        let shape = u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && u.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
        anyhow::ensure!(
            shape && (USERNAME_MIN_CHARS..=USERNAME_MAX_CHARS).contains(&u.len()) && u.to_ascii_lowercase().ends_with("bot"),
            "[telegram] bot_username {:?} is not a bot's username: letters, digits and _, {USERNAME_MIN_CHARS} to {USERNAME_MAX_CHARS} long, ending in \"bot\"",
            self.bot_username
        );
        let api = url::Url::parse(&self.api_url).map_err(|e| anyhow::anyhow!("[telegram] api_url {:?} is not an address: {e}", self.api_url))?;
        let local = api.host_str().is_some_and(|h| h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()));
        anyhow::ensure!(api.scheme() == "https" || (api.scheme() == "http" && local), "[telegram] api_url {:?} must be https (plain http only to this machine)", self.api_url);
        Ok(())
    }

    /// The bot's username without the @.
    pub fn username(&self) -> &str {
        self.bot_username.trim_start_matches('@')
    }

    /// The address that opens the bot with a link's token.
    pub fn link_url(&self, token: &str) -> String {
        format!("https://t.me/{}?start={token}", self.username())
    }
}

/// The configured bot's settings, when the channel is on.
pub fn settings(k: &Kernel) -> Option<&Settings> {
    k.cfg.telegram.as_ref().filter(|t| t.enabled)
}

/// The bot's token from the vault, when it is there and the vault is open.
fn token(k: &Kernel) -> Option<String> {
    k.vault.get(TOKEN_SECRET).ok().flatten().map(|s| s.expose().to_string()).filter(|t| !t.trim().is_empty())
}

/// Whether people can link Telegram: it is on and the bot's token is in the vault.
pub fn available(k: &Kernel) -> bool {
    settings(k).is_some() && token(k).is_some()
}

/// The channel with its bot.
pub struct Telegram {
    pub bot: Bot,
    pub settings: Settings,
}

impl Telegram {
    /// The channel as configured now: None while it is off or has no token.
    pub fn now(k: &Kernel) -> anyhow::Result<Option<Telegram>> {
        let (Some(settings), Some(token)) = (settings(k), token(k)) else { return Ok(None) };
        Ok(Some(Telegram { bot: Bot::new(&settings.api_url, &token)?, settings: settings.clone() }))
    }

    /// Take what Telegram has from the channel's next update on, waiting
    /// up to `wait`. Each update is marked taken before it is handled, so a
    /// crash midway never runs a message twice.
    pub async fn poll_once(&self, k: &Arc<Kernel>, wait: Duration) -> anyhow::Result<usize> {
        let from = k.read(|s| s.channels.next_update(CHANNEL));
        let updates = self.bot.updates(from, wait).await?;
        for u in &updates {
            let polled = super::Change::Polled { channel: CHANNEL.into(), next: u.update_id + 1 };
            k.emit(&format!("channel:{CHANNEL}"), crate::events::Ev::Channel(polled)).await?;
            if let Err(e) = inbound::handle(k, self, u).await {
                tracing::warn!("telegram: update {} not handled: {e:#}", u.update_id);
            }
        }
        Ok(updates.len())
    }
}

#[async_trait::async_trait]
impl Outbound for Telegram {
    fn id(&self) -> &'static str {
        CHANNEL
    }

    fn pieces(&self, text: &str) -> Vec<String> {
        api::pieces(text, api::MESSAGE_MAX_UTF16)
    }

    /// A private chat has no threads: `thread` is never set here.
    async fn say(&self, to: &Binding, _thread: Option<&str>, piece: &str) -> anyhow::Result<()> {
        self.bot.send(&to.chat, piece, &[]).await.map(|_| ())
    }

    async fn ask(&self, to: &Binding, ask: &Ask) -> anyhow::Result<String> {
        let mut buttons = vec![];
        if !ask.actions.is_empty() {
            for act in &ask.actions {
                let cb = match act.action.as_str() {
                    "approve" => Some(format!("{}{}", inbound::APPROVE, ask.item)),
                    "reject" => Some(format!("{}{}", inbound::REJECT, ask.item)),
                    "always" => Some(format!("pw:{}", ask.item)),
                    "answer" => Some(format!("pa:{}", ask.item)),
                    "decline" => Some(format!("pd:{}", ask.item)),
                    other => other
                        .strip_prefix("grace_cancel:")
                        .map(|r| format!("gc:{r}:{}", ask.item))
                        .or_else(|| other.strip_prefix("grace_send_now:").map(|r| format!("gs:{r}:{}", ask.item)))
                        .or_else(|| other.strip_prefix("opt:").map(|idx| format!("op:{idx}:{}", ask.item))),
                };
                if let Some(callback_data) = cb.filter(|c| c.len() <= 64) {
                    buttons.push(Button { text: act.label.clone(), callback_data: Some(callback_data), url: None });
                }
            }
        } else if ask.decide {
            buttons.push(Button { text: "Approve".into(), callback_data: Some(format!("{}{}", inbound::APPROVE, ask.item)), url: None });
            buttons.push(Button { text: "Reject".into(), callback_data: Some(format!("{}{}", inbound::REJECT, ask.item)), url: None });
        }
        if let Some(url) = &ask.open_url {
            buttons.push(Button { text: if ask.decide { "Change".into() } else { "Open in Magnus".into() }, callback_data: None, url: Some(url.clone()) });
        }
        let text = api::pieces(&ask.text, api::MESSAGE_MAX_UTF16).into_iter().next().unwrap_or_default();
        Ok(self.bot.send(&to.chat, &text, &buttons).await?.to_string())
    }

    async fn settle(&self, to: &Binding, message: &str, outcome: &str) -> anyhow::Result<()> {
        let text = api::pieces(outcome, api::MESSAGE_MAX_UTF16).into_iter().next().unwrap_or_default();
        self.bot.edit(&to.chat, message, &text).await
    }
}

#[async_trait::async_trait]
impl super::driver::ChannelDriver for Telegram {
    fn descriptor(&self) -> super::driver::ChannelDescriptor {
        super::driver::ChannelDescriptor {
            id: CHANNEL,
            title: "Telegram",
            capabilities: super::driver::ChannelCapabilities { interactive_approvals: true, threads: false, attachments: true, voice_notes: true, direct_link: true },
        }
    }
}

/// The poller and the sender, while `[telegram]` is on. Each asks the
/// vault for the token again until there is one, so the owner can add it
/// without a restart.
pub fn schedule(k: Arc<Kernel>) {
    if settings(&k).is_none() {
        return;
    }
    let poller = k.clone();
    tokio::spawn(async move {
        let mut held = None;
        loop {
            match refreshed(&poller, &mut held) {
                Ok(Some(tg)) => {
                    if let Err(e) = tg.poll_once(&poller, api::POLL_WAIT_SECS).await {
                        tracing::warn!("telegram: {e:#}");
                        tokio::time::sleep(POLL_RETRY_SECS).await;
                    }
                }
                Ok(None) => tokio::time::sleep(TOKEN_RECHECK_SECS).await,
                Err(e) => {
                    tracing::warn!("telegram: {e:#}");
                    tokio::time::sleep(TOKEN_RECHECK_SECS).await;
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut held = None;
        let mut seen = super::deliver::Seen::default();
        let mut tick = tokio::time::interval(super::deliver::DELIVER_EVERY_SECS);
        loop {
            tick.tick().await;
            match refreshed(&k, &mut held) {
                Ok(Some(tg)) => super::deliver::sweep(&k, tg, &mut seen, chrono::Utc::now()).await,
                Ok(None) => {}
                Err(e) => tracing::warn!("telegram: {e:#}"),
            }
        }
    });
}

/// The channel as configured now, its client made again only when the
/// token changed. None while it is off or has no token.
fn refreshed<'a>(k: &Kernel, held: &'a mut Option<(String, Telegram)>) -> anyhow::Result<Option<&'a Telegram>> {
    let (Some(settings), Some(token)) = (settings(k), token(k)) else {
        *held = None;
        return Ok(None);
    };
    if held.as_ref().is_none_or(|(t, _)| *t != token) {
        *held = Some((token.clone(), Telegram { bot: Bot::new(&settings.api_url, &token)?, settings: settings.clone() }));
    }
    Ok(held.as_ref().map(|(_, tg)| tg))
}

#[cfg(test)]
#[path = "telegram_tests.rs"]
pub(crate) mod tests;
