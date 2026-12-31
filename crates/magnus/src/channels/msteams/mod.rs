//! Microsoft Teams Bot Framework channel (`msteams`):
//! OAuth2 client-credentials reply client, Adaptive Card approvals,
//! Bot Framework activity delivery, and capability advertisement.

pub mod inbound;
pub mod verify;

use super::driver::{ChannelCapabilities, ChannelDescriptor, ChannelDriver};
use super::routes::ChannelView;
use super::slack::verify::Taken;
use super::{Ask, Binding, Outbound};
use crate::kernel::Kernel;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Channel ID in events, preferences, and API routes.
pub const CHANNEL: &str = "msteams";
/// Vault secret storing the Microsoft App client secret.
pub const APP_SECRET: &str = "msteams_app_secret";
/// Bot Framework Activity webhook path.
pub const MESSAGES_PATH: &str = "/channels/msteams/messages";
/// Exempted from client device-certificate pairing because it verifies Microsoft JWTs.
pub const PUBLIC_PATHS: [(&str, &str); 1] = [("POST", MESSAGES_PATH)];
/// Maximum accepted inbound activity payload bytes (256 KiB).
pub const MAX_ACTIVITY_BYTES: usize = 256 * 1024;
/// Maximum Bot Framework outbound text piece length.
pub const PIECE_MAX_CHARS: usize = 12_000;
/// Refresh OAuth2 access tokens this many seconds before expiry.
const TOKEN_SAFETY_MARGIN_SECS: i64 = 60;
const CONNECT_WAIT_SECS: Duration = Duration::from_secs(10);
const CALL_TIMEOUT_SECS: Duration = Duration::from_secs(20);

fn default_token_url() -> String {
    "https://login.microsoftonline.com/botframework.com/oauth2/v2.0/token".into()
}

fn default_jwks_url() -> String {
    "https://login.botframework.com/v1/.well-known/keys".into()
}

/// `[msteams]` configuration section.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    pub app_id: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default = "default_token_url")]
    pub token_url: String,
    #[serde(default = "default_jwks_url")]
    pub jwks_url: String,
    #[serde(default)]
    pub allowed_service_urls: Vec<String>,
    #[serde(default)]
    pub allowed_issuers: Vec<String>,
}

impl Settings {
    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.app_id.trim().is_empty(), "[msteams] app_id cannot be empty");
        super::driver::check_https_or_local("msteams", "token_url", &self.token_url)?;
        super::driver::check_https_or_local("msteams", "jwks_url", &self.jwks_url)?;
        for u in &self.allowed_service_urls {
            super::driver::check_https_or_local("msteams", "allowed_service_urls", u)?;
        }
        Ok(())
    }
}

/// Cached `(access_token, expires_at)` protected by an async mutex.
pub type TokenCache = Arc<Mutex<Option<(String, DateTime<Utc>)>>>;

/// Per-Kernel in-memory caches held for the Microsoft Teams channel.
#[derive(Default)]
pub struct Pending {
    pub taken: Taken,
    pub jwks: verify::JwksCache,
    pub oauth_token: TokenCache,
}

pub fn settings(k: &Kernel) -> Option<&Settings> {
    k.cfg.msteams.as_ref().filter(|s| s.enabled)
}

pub fn app_secret(k: &Kernel) -> Option<String> {
    k.vault.get(APP_SECRET).ok().flatten().map(|s| s.expose().trim().to_string()).filter(|s| !s.is_empty())
}

pub fn available(k: &Kernel) -> bool {
    settings(k).is_some() && app_secret(k).is_some()
}

pub fn view(k: &Kernel, person: &str) -> ChannelView {
    let b = k.read(|s| s.channels.binding_of(person, CHANNEL).cloned());
    let account = b.as_ref().and_then(|x| x.name.clone());
    ChannelView { id: CHANNEL, configured: settings(k).is_some(), available: available(k), linked: b.is_some(), account, report: None }
}

pub fn encode_chat(service_url: &str, conversation_id: &str) -> String {
    format!("{service_url}|{conversation_id}")
}

pub fn decode_chat(chat: &str) -> Result<(&str, &str)> {
    let (svc, conv) = chat.split_once('|').ok_or_else(|| anyhow!("invalid msteams chat target"))?;
    anyhow::ensure!(!svc.is_empty() && !conv.is_empty(), "empty msteams chat target");
    Ok((svc, conv))
}

/// Active Bot Framework client.
pub struct Msteams {
    http: reqwest::Client,
    settings: Settings,
    app_secret: String,
    token_cache: TokenCache,
}

impl Msteams {
    pub fn now(k: &Kernel) -> Result<Option<Self>> {
        let (Some(cfg), Some(secret)) = (settings(k), app_secret(k)) else { return Ok(None) };
        let http = crate::egress_client::configured(CONNECT_WAIT_SECS, CALL_TIMEOUT_SECS)?;
        Ok(Some(Self { http, settings: cfg.clone(), app_secret: secret, token_cache: k.msteams.oauth_token.clone() }))
    }

    async fn bearer(&self) -> Result<String> {
        let mut guard = self.token_cache.lock().await;
        let now = Utc::now();
        if let Some((tok, exp)) = guard.as_ref() {
            if *exp > now + chrono::Duration::seconds(TOKEN_SAFETY_MARGIN_SECS) {
                return Ok(tok.clone());
            }
        }
        let form = [
            ("grant_type", "client_credentials"),
            ("client_id", self.settings.app_id.as_str()),
            ("client_secret", self.app_secret.as_str()),
            ("scope", "https://api.botframework.com/.default"),
        ];
        let resp = self.http.post(&self.settings.token_url).form(&form).send().await?;
        anyhow::ensure!(resp.status().is_success(), "msteams OAuth token request failed ({})", resp.status());
        let v: Value = resp.json().await?;
        let tok = v["access_token"].as_str().ok_or_else(|| anyhow!("msteams OAuth response missing access_token"))?.to_string();
        let expires_in = v["expires_in"].as_i64().unwrap_or(3600).max(120);
        let exp = now + chrono::Duration::seconds(expires_in);
        *guard = Some((tok.clone(), exp));
        Ok(tok)
    }

    pub async fn post_activity(&self, chat: &str, reply_to_id: Option<&str>, payload: Value) -> Result<String> {
        let (raw_service_url, conv_id) = decode_chat(chat)?;
        let service_url = verify::validate_service_url(&self.settings, raw_service_url)?;
        let tok = self.bearer().await?;
        let endpoint = format!("{service_url}/v3/conversations/{conv_id}/activities");
        let mut body = payload;
        if let Some(reply_id) = reply_to_id.filter(|s| !s.is_empty()) {
            body["replyToId"] = json!(reply_id);
        }
        let resp = self.http.post(endpoint).bearer_auth(tok).json(&body).send().await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(json!({}));
        anyhow::ensure!(status.is_success(), "msteams activity send failed ({status})");
        Ok(v["id"].as_str().unwrap_or("sent").to_string())
    }

    pub async fn update_activity(&self, chat: &str, activity_id: &str, payload: Value) -> Result<()> {
        let (raw_service_url, conv_id) = decode_chat(chat)?;
        let service_url = verify::validate_service_url(&self.settings, raw_service_url)?;
        let tok = self.bearer().await?;
        let endpoint = format!("{service_url}/v3/conversations/{conv_id}/activities/{activity_id}");
        let resp = self.http.put(endpoint).bearer_auth(tok).json(&payload).send().await?;
        anyhow::ensure!(resp.status().is_success(), "msteams activity update failed ({})", resp.status());
        Ok(())
    }
}

fn approval_card(ask: &Ask) -> Value {
    let mut actions = Vec::new();
    if !ask.actions.is_empty() {
        for act in &ask.actions {
            actions.push(json!({
                "type": "Action.Submit",
                "title": act.label,
                "data": { "magnus_action": act.action, "item": ask.item }
            }));
        }
    } else if ask.decide {
        actions.push(json!({
            "type": "Action.Submit",
            "title": "Approve",
            "data": { "magnus_action": "approve", "item": ask.item }
        }));
        actions.push(json!({
            "type": "Action.Submit",
            "title": "Reject",
            "data": { "magnus_action": "reject", "item": ask.item }
        }));
    }
    if let Some(url) = &ask.open_url {
        actions.push(json!({
            "type": "Action.OpenUrl",
            "title": if ask.decide || !ask.actions.is_empty() { "Change" } else { "Open in Magnus" },
            "url": url
        }));
    }
    json!({
        "type": "message",
        "text": ask.text,
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": [{ "type": "TextBlock", "text": ask.text, "wrap": true }],
                "actions": actions
            }
        }]
    })
}

fn settled_card(outcome: &str) -> Value {
    json!({
        "type": "message",
        "text": outcome,
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.4",
                "body": [{ "type": "TextBlock", "text": outcome, "wrap": true }],
                "actions": []
            }
        }]
    })
}

#[async_trait::async_trait]
impl Outbound for Msteams {
    fn id(&self) -> &'static str {
        CHANNEL
    }

    fn pieces(&self, text: &str) -> Vec<String> {
        super::telegram::api::pieces(text, PIECE_MAX_CHARS)
    }

    async fn say(&self, to: &Binding, thread: Option<&str>, piece: &str) -> Result<()> {
        let target = thread.unwrap_or(&to.chat);
        self.post_activity(target, None, json!({ "type": "message", "text": piece })).await.map(|_| ())
    }

    async fn ask(&self, to: &Binding, ask: &Ask) -> Result<String> {
        self.post_activity(&to.chat, None, approval_card(ask)).await
    }

    async fn settle(&self, to: &Binding, message: &str, outcome: &str) -> Result<()> {
        self.update_activity(&to.chat, message, settled_card(outcome)).await
    }
}

#[async_trait::async_trait]
impl ChannelDriver for Msteams {
    fn descriptor(&self) -> ChannelDescriptor {
        ChannelDescriptor {
            id: CHANNEL,
            title: "Microsoft Teams",
            capabilities: ChannelCapabilities { interactive_approvals: true, threads: true, attachments: false, voice_notes: false, direct_link: false },
        }
    }
}

pub fn router() -> axum::Router<Arc<Kernel>> {
    inbound::router()
}

pub fn schedule(k: Arc<Kernel>) {
    if settings(&k).is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut seen = super::deliver::Seen::default();
        let mut tick = tokio::time::interval(super::deliver::DELIVER_EVERY_SECS);
        loop {
            tick.tick().await;
            match Msteams::now(&k) {
                Ok(Some(ms)) => {
                    let now = chrono::Utc::now();
                    super::deliver::sweep(&k, &ms, &mut seen, now).await;
                    inbound::sweep_asked(&k, &ms, now).await;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("msteams: {e:#}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::AskButton;

    #[test]
    fn approval_card_renders_grace_and_multi_choice_actions() {
        let ask = Ask {
            item: "item_grace_1".into(),
            text: "Sending email in 2m".into(),
            open_url: Some("https://magnus.example/#/briefing".into()),
            decide: false,
            actions: vec![
                AskButton { action: "grace_cancel:2".into(), label: "Cancel".into(), style: "danger" },
                AskButton { action: "grace_send_now:2".into(), label: "Send now".into(), style: "primary" },
            ],
            signed_links: vec![],
        };
        let card = approval_card(&ask);
        let actions = card["attachments"][0]["content"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0]["data"]["magnus_action"], "grace_cancel:2");
        assert_eq!(actions[1]["data"]["magnus_action"], "grace_send_now:2");
        assert_eq!(actions[2]["type"], "Action.OpenUrl");
    }
}
