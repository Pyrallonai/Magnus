//! The app's channel routes: which channels the server offers and whether
//! the person linked each, a one-time link to connect, and unlinking.

use super::telegram::{self, CHANNEL};
use super::Change;
use crate::api_error::{refuse, ApiResult};
use crate::events::Ev;
use crate::extract::Caller;
use crate::kernel::Kernel;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::sync::Arc;

type K = State<Arc<Kernel>>;

/// `GET /v1/channels`.
#[derive(Serialize, Debug, PartialEq)]
pub struct Channels {
    pub channels: Vec<ChannelView>,
}

/// One channel as the person sees it.
#[derive(Serialize, Debug, PartialEq)]
pub struct ChannelView {
    pub id: &'static str,
    /// The server offers it: it is on and its bot's token is in the vault.
    pub available: bool,
    /// The server has it turned on, though it may not be offered yet (Slack
    /// waits for an admin to add Magnus to the workspace).
    pub configured: bool,
    /// The person linked an account on it.
    pub linked: bool,
    /// That account, as the channel names it (a Telegram @username).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Where the person's work can post a report for their company (Slack's
    /// report channel, as `#name`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

/// `POST /v1/channels/telegram/link`: where the person goes to link.
#[derive(Serialize, Debug, PartialEq)]
pub struct Link {
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

/// `DELETE /v1/channels/telegram`.
#[derive(Serialize, Debug, PartialEq)]
pub struct Unlinked {
    pub linked: bool,
}

pub fn router() -> Router<Arc<Kernel>> {
    Router::new()
        .route("/v1/channels", get(list))
        .route("/v1/channels/telegram/link", post(link))
        .route("/v1/channels/telegram", delete(unlink))
        .merge(super::slack::router())
        .merge(super::decide_link::router())
        .merge(super::email_cc::router())
        .merge(super::msteams::router())
        .merge(super::whatsapp::router())
}

/// The channels for `person` on this server.
pub fn channels(k: &Kernel, person: &str) -> Channels {
    Channels { channels: super::driver::views(k, person) }
}

async fn list(State(k): K, Caller(p): Caller) -> ApiResult {
    Ok(Json(channels(&k, &p.id)).into_response())
}

async fn link(State(k): K, Caller(p): Caller) -> ApiResult {
    let Some(settings) = telegram::settings(&k).filter(|_| telegram::available(&k)) else {
        return refuse(StatusCode::CONFLICT, "Telegram is not set up on this server");
    };
    let now = Utc::now();
    let token = k.channel_links.make(super::Holder::Person(p.id.clone()), CHANNEL, now);
    let expires_at = now + chrono::Duration::minutes(super::LINK_TOKEN_MINUTES);
    Ok(Json(Link { url: settings.link_url(&token), expires_at }).into_response())
}

async fn unlink(State(k): K, Caller(p): Caller) -> ApiResult {
    if let Some(b) = k.read(|s| s.channels.binding_of(&p.id, CHANNEL).cloned()) {
        let c = Change::Unlinked { person: p.id.clone(), channel: CHANNEL.into(), account: b.account, by: "app".into(), at: Utc::now() };
        k.emit(&format!("person:{}", p.id), Ev::Channel(c)).await?;
    }
    Ok(Json(Unlinked { linked: false }).into_response())
}
