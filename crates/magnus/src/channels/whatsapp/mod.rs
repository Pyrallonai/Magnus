//! WhatsApp Cloud API channel (`whatsapp`):
//! Meta Graph API message sender, interactive approval reply-buttons,
//! and verified webhook delivery sweep.

pub mod inbound;

use super::driver::{ChannelCapabilities, ChannelDescriptor, ChannelDriver};
use super::routes::ChannelView;
use super::slack::verify::Taken;
use super::{Ask, Binding, Outbound};
use crate::kernel::Kernel;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Channel ID in events, preferences, and API routes.
pub const CHANNEL: &str = "whatsapp";
/// Vault secret holding the WhatsApp Cloud API bearer access token.
pub const ACCESS_TOKEN_SECRET: &str = "whatsapp_access_token";
/// Vault secret holding the Meta App Secret used to verify `X-Hub-Signature-256`.
pub const APP_SECRET: &str = "whatsapp_app_secret";
/// Vault secret holding the webhook verification challenge token (`GET /channels/whatsapp/webhook`).
pub const VERIFY_TOKEN_SECRET: &str = "whatsapp_verify_token";
/// Webhook endpoint path for Meta verification and inbound Cloud API payloads.
pub const WEBHOOK_PATH: &str = "/channels/whatsapp/webhook";
/// Exempted from device-certificate pairing because `GET` verifies token and `POST` verifies HMAC.
pub const PUBLIC_PATHS: [(&str, &str); 2] = [("GET", WEBHOOK_PATH), ("POST", WEBHOOK_PATH)];
/// Hard limit on inbound webhook body size (256 KiB).
pub const MAX_WEBHOOK_BYTES: usize = 256 * 1024;
/// Maximum text message length allowed by WhatsApp Cloud API.
pub const MESSAGE_MAX_CHARS: usize = 4096;
/// Maximum reply button label length allowed by WhatsApp Cloud API.
pub const BUTTON_TITLE_MAX_CHARS: usize = 20;
/// Maximum interactive message body length allowed by WhatsApp Cloud API.
pub const INTERACTIVE_BODY_MAX_CHARS: usize = 1024;
/// Maximum interactive reply buttons supported by WhatsApp Cloud API.
pub const WHATSAPP_MAX_BUTTONS: usize = 3;
/// Interactive button ID prefixes.
pub const APPROVE_PREFIX: &str = "approve:";
pub const REJECT_PREFIX: &str = "reject:";
pub const ACTION_PREFIX: &str = "act:";
const CONNECT_WAIT_SECS: Duration = Duration::from_secs(10);
const CALL_TIMEOUT_SECS: Duration = Duration::from_secs(20);

fn default_api_url() -> String {
    "https://graph.facebook.com/v21.0".into()
}

/// `[whatsapp]` configuration section.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    pub phone_number_id: String,
    #[serde(default = "default_api_url")]
    pub api_url: String,
}

impl Settings {
    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.phone_number_id.trim().is_empty(), "[whatsapp] phone_number_id cannot be empty");
        super::driver::check_https_or_local("whatsapp", "api_url", &self.api_url)?;
        Ok(())
    }
}

/// Per-Kernel deduplication cache for WhatsApp message IDs.
#[derive(Default)]
pub struct Pending {
    pub taken: Taken,
}

pub fn settings(k: &Kernel) -> Option<&Settings> {
    k.cfg.whatsapp.as_ref().filter(|s| s.enabled)
}

fn secret(k: &Kernel, name: &str) -> Option<String> {
    k.vault.get(name).ok().flatten().map(|s| s.expose().trim().to_string()).filter(|s| !s.is_empty())
}

pub fn available(k: &Kernel) -> bool {
    settings(k).is_some() && secret(k, ACCESS_TOKEN_SECRET).is_some() && secret(k, APP_SECRET).is_some()
}

pub fn view(k: &Kernel, person: &str) -> ChannelView {
    let b = k.read(|s| s.channels.binding_of(person, CHANNEL).cloned());
    let account = b.as_ref().map(|x| x.name.clone().unwrap_or_else(|| x.account.clone()));
    ChannelView { id: CHANNEL, configured: settings(k).is_some(), available: available(k), linked: b.is_some(), account, report: None }
}

/// Active WhatsApp Cloud API client.
pub struct Whatsapp {
    http: reqwest::Client,
    settings: Settings,
    access_token: String,
}

impl Whatsapp {
    pub fn now(k: &Kernel) -> Result<Option<Self>> {
        let (Some(cfg), Some(tok)) = (settings(k), secret(k, ACCESS_TOKEN_SECRET)) else {
            return Ok(None);
        };
        let http = crate::egress_client::configured(CONNECT_WAIT_SECS, CALL_TIMEOUT_SECS)?;
        Ok(Some(Self { http, settings: cfg.clone(), access_token: tok }))
    }

    fn endpoint(&self) -> String {
        format!("{}/{}/messages", self.settings.api_url.trim_end_matches('/'), self.settings.phone_number_id.trim())
    }

    async fn post_graph(&self, payload: Value) -> Result<String> {
        let resp = self.http.post(self.endpoint()).bearer_auth(&self.access_token).json(&payload).send().await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(json!({}));
        anyhow::ensure!(status.is_success(), "WhatsApp Cloud API failed ({status}): {v}");
        let id = v.pointer("/messages/0/id").and_then(Value::as_str).unwrap_or("sent").to_string();
        Ok(id)
    }

    pub async fn send_text(&self, to: &str, text: &str) -> Result<String> {
        self.post_graph(json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to,
            "type": "text",
            "text": { "preview_url": false, "body": text }
        }))
        .await
    }
}

fn interactive_ask(to: &str, ask: &Ask) -> Value {
    let full = match &ask.open_url {
        Some(u) => format!("{}\n\n{u}", ask.text),
        None => ask.text.clone(),
    };
    let body_text: String = full.chars().take(INTERACTIVE_BODY_MAX_CHARS).collect();
    let buttons: Vec<Value> = if !ask.actions.is_empty() {
        ask.actions
            .iter()
            .take(WHATSAPP_MAX_BUTTONS)
            .map(|act| {
                let id = match act.action.as_str() {
                    "approve" => format!("{APPROVE_PREFIX}{}", ask.item),
                    "reject" => format!("{REJECT_PREFIX}{}", ask.item),
                    other => format!("{ACTION_PREFIX}{other}:{}", ask.item),
                };
                let title: String = act.label.chars().take(BUTTON_TITLE_MAX_CHARS).collect();
                json!({ "type": "reply", "reply": { "id": id, "title": title } })
            })
            .collect()
    } else {
        let approve_title: String = "Approve".chars().take(BUTTON_TITLE_MAX_CHARS).collect();
        let reject_title: String = "Reject".chars().take(BUTTON_TITLE_MAX_CHARS).collect();
        vec![
            json!({ "type": "reply", "reply": { "id": format!("{APPROVE_PREFIX}{}", ask.item), "title": approve_title } }),
            json!({ "type": "reply", "reply": { "id": format!("{REJECT_PREFIX}{}", ask.item), "title": reject_title } }),
        ]
    };
    json!({
        "messaging_product": "whatsapp",
        "recipient_type": "individual",
        "to": to,
        "type": "interactive",
        "interactive": {
            "type": "button",
            "body": { "text": body_text },
            "action": { "buttons": buttons }
        }
    })
}

#[async_trait::async_trait]
impl Outbound for Whatsapp {
    fn id(&self) -> &'static str {
        CHANNEL
    }

    fn pieces(&self, text: &str) -> Vec<String> {
        super::telegram::api::pieces(text, MESSAGE_MAX_CHARS)
    }

    async fn say(&self, to: &Binding, _thread: Option<&str>, piece: &str) -> Result<()> {
        self.send_text(&to.chat, piece).await.map(|_| ())
    }

    async fn ask(&self, to: &Binding, ask: &Ask) -> Result<String> {
        if !ask.actions.is_empty() || ask.decide {
            self.post_graph(interactive_ask(&to.chat, ask)).await
        } else {
            let full = match &ask.open_url {
                Some(u) => format!("{}\n\n{u}", ask.text),
                None => ask.text.clone(),
            };
            let text: String = full.chars().take(MESSAGE_MAX_CHARS).collect();
            self.send_text(&to.chat, &text).await
        }
    }

    async fn settle(&self, to: &Binding, _message: &str, outcome: &str) -> Result<()> {
        let short = outcome.lines().last().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(outcome);
        let capped: String = short.chars().take(MESSAGE_MAX_CHARS).collect();
        self.send_text(&to.chat, &capped).await.map(|_| ())
    }
}

#[async_trait::async_trait]
impl ChannelDriver for Whatsapp {
    fn descriptor(&self) -> ChannelDescriptor {
        ChannelDescriptor {
            id: CHANNEL,
            title: "WhatsApp",
            capabilities: ChannelCapabilities { interactive_approvals: true, threads: false, attachments: false, voice_notes: false, direct_link: true },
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
            match Whatsapp::now(&k) {
                Ok(Some(wa)) => {
                    let now = chrono::Utc::now();
                    super::deliver::sweep(&k, &wa, &mut seen, now).await;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("whatsapp: {e:#}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::AskButton;

    #[test]
    fn interactive_ask_renders_custom_actions_capped_at_three() {
        let ask = Ask {
            item: "item_grace_2".into(),
            text: "Sending email in 2m".into(),
            open_url: None,
            decide: false,
            actions: vec![
                AskButton { action: "grace_cancel:3".into(), label: "Cancel".into(), style: "danger" },
                AskButton { action: "grace_send_now:3".into(), label: "Send now".into(), style: "primary" },
                AskButton { action: "approve".into(), label: "Approve".into(), style: "primary" },
                AskButton { action: "reject".into(), label: "Reject".into(), style: "danger" },
            ],
            signed_links: vec![],
        };
        let payload = interactive_ask("15551234567", &ask);
        let buttons = payload["interactive"]["action"]["buttons"].as_array().unwrap();
        assert_eq!(buttons.len(), WHATSAPP_MAX_BUTTONS);
        assert_eq!(buttons[0]["reply"]["id"], "act:grace_cancel:3:item_grace_2");
        assert_eq!(buttons[1]["reply"]["id"], "act:grace_send_now:3:item_grace_2");
        assert_eq!(buttons[2]["reply"]["id"], "approve:item_grace_2");
    }
}
