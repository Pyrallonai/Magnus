//! Inbound Email-CC channel with fail-closed SPF/DKIM/DMARC enforcement,
//! auto-reply suppression, and privacy-preserving CC reply scoping.

pub mod auth;
pub mod inbound;

use super::driver::{ChannelCapabilities, ChannelDescriptor, ChannelDriver};
use super::routes::ChannelView;
use super::slack::verify::Taken;
use super::{Ask, Binding, Outbound};
use crate::kernel::Kernel;
use crate::mail_config::Mail;
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Channel ID in events, preferences, and API routes.
pub const CHANNEL: &str = "email_cc";
/// Vault secret holding the inbound mail gateway HMAC-SHA256 shared secret.
pub const WEBHOOK_SECRET: &str = "email_cc_webhook_secret";
/// Public webhook path receiving verified inbound emails from the gateway.
pub const INBOUND_PATH: &str = "/channels/email/inbound";
/// Exempted from client-device pairing because it self-authenticates via HMAC.
pub const PUBLIC_PATHS: [(&str, &str); 1] = [("POST", INBOUND_PATH)];
/// Hard limit per email piece when splitting outbound replies.
const PIECE_MAX_CHARS: usize = 16_000;
/// Connect and request timeouts for outbound HTTP mail relay calls.
const CONNECT_WAIT_SECS: Duration = Duration::from_secs(10);
const CALL_TIMEOUT_SECS: Duration = Duration::from_secs(20);

fn default_require_dmarc() -> bool {
    true
}

fn default_max_body_bytes() -> usize {
    auth::DEFAULT_MAX_BODY_BYTES
}

/// `[email_cc]` configuration section.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub enabled: bool,
    /// Inbound address people To/CC to reach their Magnus (e.g. `magnus@corp.example`).
    pub address: String,
    /// Optional domain allowlist for inbound senders (organizational suffix match).
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Require DMARC pass in addition to SPF+DKIM pass (default: true).
    #[serde(default = "default_require_dmarc")]
    pub require_dmarc: bool,
    /// Maximum accepted webhook payload size in bytes.
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    /// Optional HTTP outbound mail relay URL (when omitted, uses `[mail]` SMTP).
    #[serde(default)]
    pub relay_url: Option<String>,
}

impl Settings {
    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(auth::extract_addr_spec(&self.address).is_some(), "[email_cc] address {:?} is not a valid email address", self.address);
        anyhow::ensure!(
            (1024..=auth::MAX_INBOUND_BODY_BYTES).contains(&self.max_body_bytes),
            "[email_cc] max_body_bytes must be between 1024 and {}",
            auth::MAX_INBOUND_BODY_BYTES
        );
        for d in &self.allowed_domains {
            let trimmed = d.trim();
            anyhow::ensure!(!trimmed.is_empty() && !trimmed.contains(['@', ' ']), "[email_cc] invalid allowed_domains entry {d:?}");
        }
        if let Some(url) = &self.relay_url {
            super::driver::check_https_or_local("email_cc", "relay_url", url)?;
        }
        Ok(())
    }
}

/// In-memory deduplication state held on `Kernel`.
#[derive(Default)]
pub struct Pending {
    pub taken: Taken,
}

pub fn settings(k: &Kernel) -> Option<&Settings> {
    k.cfg.email_cc.as_ref().filter(|s| s.enabled)
}

pub fn webhook_secret(k: &Kernel) -> Option<String> {
    k.vault.get(WEBHOOK_SECRET).ok().flatten().map(|s| s.expose().trim().to_string()).filter(|s| !s.is_empty())
}

pub fn available(k: &Kernel) -> bool {
    settings(k).is_some() && webhook_secret(k).is_some() && (settings(k).and_then(|s| s.relay_url.as_ref()).is_some() || k.cfg.mail.is_some())
}

pub fn view(k: &Kernel, person: &str) -> ChannelView {
    let b = k.read(|s| s.channels.binding_of(person, CHANNEL).cloned());
    let account = b.as_ref().map(|x| x.chat.clone());
    ChannelView { id: CHANNEL, configured: settings(k).is_some(), available: available(k), linked: b.is_some(), account, report: None }
}

enum DeliveryTransport {
    Relay { http: reqwest::Client, url: String },
    Smtp { mail: Mail, secret: Option<String> },
}

/// Outbound driver for the `email_cc` channel.
pub struct EmailCc {
    transport: DeliveryTransport,
    from_address: String,
}

impl EmailCc {
    pub fn now(k: &Kernel) -> Result<Option<Self>> {
        let Some(cfg) = settings(k) else { return Ok(None) };
        if let Some(url) = &cfg.relay_url {
            let http = crate::egress_client::configured(CONNECT_WAIT_SECS, CALL_TIMEOUT_SECS)?;
            return Ok(Some(Self { transport: DeliveryTransport::Relay { http, url: url.clone() }, from_address: cfg.address.clone() }));
        }
        if let Some(mail) = k.cfg.mail.clone() {
            let secret = crate::mailer::mail_secret(k)?;
            return Ok(Some(Self { transport: DeliveryTransport::Smtp { mail, secret }, from_address: cfg.address.clone() }));
        }
        Ok(None)
    }

    pub async fn send_email(&self, to: &str, subject: &str, in_reply_to: Option<&str>, text: &str) -> Result<()> {
        match &self.transport {
            DeliveryTransport::Relay { http, url } => {
                let body = json!({
                    "from": self.from_address,
                    "to": to,
                    "subject": subject,
                    "in_reply_to": in_reply_to,
                    "text": text,
                });
                let resp = http.post(url).json(&body).send().await?;
                anyhow::ensure!(resp.status().is_success(), "email_cc relay returned HTTP {}", resp.status());
                Ok(())
            }
            DeliveryTransport::Smtp { mail, secret } => crate::mailer::send_with_secret(mail, secret.as_deref(), to, subject, in_reply_to, text.to_string()).await,
        }
    }
}

#[async_trait::async_trait]
impl Outbound for EmailCc {
    fn id(&self) -> &'static str {
        CHANNEL
    }

    fn pieces(&self, text: &str) -> Vec<String> {
        super::telegram::api::pieces(text, PIECE_MAX_CHARS)
    }

    async fn say(&self, to: &Binding, thread: Option<&str>, piece: &str) -> Result<()> {
        self.send_email(&to.chat, "Re: Magnus", thread, piece).await
    }

    async fn ask(&self, to: &Binding, ask: &Ask) -> Result<String> {
        let mut body = ask.text.clone();
        if !ask.signed_links.is_empty() {
            body.push_str("\n\nQuick actions:");
            for (label, url) in &ask.signed_links {
                body.push_str(&format!("\n- {label}: {url}"));
            }
        }
        if let Some(u) = &ask.open_url {
            body.push_str(&format!("\n\nReview and decide in Magnus: {u}"));
        }
        let subject = if ask.decide { "Magnus approval needed" } else { "Magnus needs your input" };
        self.send_email(&to.chat, subject, None, &body).await?;
        Ok(format!("email:{}:{}", to.person, ask.item))
    }

    async fn settle(&self, _to: &Binding, _message: &str, _outcome: &str) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl ChannelDriver for EmailCc {
    fn descriptor(&self) -> ChannelDescriptor {
        ChannelDescriptor {
            id: CHANNEL,
            title: "Email",
            capabilities: ChannelCapabilities { interactive_approvals: false, threads: true, attachments: true, voice_notes: false, direct_link: true },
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
            match EmailCc::now(&k) {
                Ok(Some(ec)) => {
                    let now = chrono::Utc::now();
                    super::deliver::sweep(&k, &ec, &mut seen, now).await;
                    inbound::sweep_asked(&k, &ec, now).await;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("email_cc: {e:#}"),
            }
        }
    });
}
