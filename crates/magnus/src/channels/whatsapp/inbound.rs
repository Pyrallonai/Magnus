//! WhatsApp Cloud API webhook verification (`GET`), constant-time
//! `X-Hub-Signature-256` payload verification (`POST`), `LINK <code>` / app-claim
//! identity binding, interactive button decisions, and message intake.

use super::{secret, settings, Whatsapp, APPROVE_PREFIX, APP_SECRET, CHANNEL, REJECT_PREFIX, VERIFY_TOKEN_SECRET};
use crate::api_error::{refuse, ApiResult};
use crate::channels::driver::{bind_account, unlink_account};
use crate::channels::intake::{self, Incoming};
use crate::channels::{deliver, turn, Account, Holder};
use crate::extract::Caller;
use crate::kernel::Kernel;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;

type K = State<Arc<Kernel>>;

const CHALLENGE_MAX_CHARS: usize = 256;
const LINKED_MSG: &str = "You are linked: this WhatsApp number is connected to your Magnus account.";
const LINK_USED_OR_EXPIRED: &str = "That link code is invalid or expired. Generate a new code in Magnus Settings.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    code: String,
}

pub fn router() -> Router<Arc<Kernel>> {
    Router::new()
        .route(super::WEBHOOK_PATH, get(verify_webhook).post(webhook_post).layer(DefaultBodyLimit::max(super::MAX_WEBHOOK_BYTES)))
        .route("/v1/channels/whatsapp/link", post(create_link))
        .route("/v1/channels/whatsapp/claim", post(claim))
        .route("/v1/channels/whatsapp", delete(unlink))
}

/// Sign `body` with Meta's `sha256=<hex>` header format (for tests).
pub fn sign_payload(app_secret: &str, body: &[u8]) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(app_secret.as_bytes()) else {
        return String::new();
    };
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn verify_signature(app_secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let Some(sig_bytes) = headers.get("x-hub-signature-256").and_then(|v| v.to_str().ok()).map(str::trim).and_then(|s| s.strip_prefix("sha256=")).and_then(|h| hex::decode(h).ok())
    else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(app_secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&sig_bytes).is_ok()
}

fn ct_equal(a: &[u8], b: &[u8]) -> bool {
    let Ok(mut expected_mac) = Hmac::<Sha256>::new_from_slice(b"magnus-wa-verify") else {
        return false;
    };
    expected_mac.update(a);
    let tag = expected_mac.finalize().into_bytes();
    let Ok(mut candidate_mac) = Hmac::<Sha256>::new_from_slice(b"magnus-wa-verify") else {
        return false;
    };
    candidate_mac.update(b);
    candidate_mac.verify_slice(&tag).is_ok()
}

async fn verify_webhook(State(k): K, Query(q): Query<HashMap<String, String>>) -> Response {
    if settings(&k).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(expected) = secret(&k, VERIFY_TOKEN_SECRET) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mode = q.get("hub.mode").map(String::as_str).unwrap_or_default();
    let token = q.get("hub.verify_token").map(String::as_str).unwrap_or_default();
    let challenge = q.get("hub.challenge").map(String::as_str).unwrap_or_default();
    if mode != "subscribe" || !ct_equal(expected.as_bytes(), token.as_bytes()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if challenge.is_empty() || challenge.chars().count() > CHALLENGE_MAX_CHARS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], challenge.to_string()).into_response()
}

async fn webhook_post(State(k): K, headers: HeaderMap, body: Bytes) -> Response {
    let Some(cfg) = settings(&k).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(app_sec) = secret(&k, APP_SECRET) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !verify_signature(&app_sec, &headers, &body) {
        tracing::info!("whatsapp: refused webhook with invalid X-Hub-Signature-256");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(wa) = Whatsapp::now(&k) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(wa) = wa else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };

    for entry in v["entry"].as_array().into_iter().flatten() {
        for change in entry["changes"].as_array().into_iter().flatten() {
            let val = &change["value"];
            if let Some(pid) = val.pointer("/metadata/phone_number_id").and_then(Value::as_str) {
                if pid != cfg.phone_number_id {
                    continue;
                }
            }
            for msg in val["messages"].as_array().into_iter().flatten() {
                if let Err(e) = handle_message(&k, &wa, val, msg).await {
                    tracing::warn!("whatsapp: message handler failed: {e:#}");
                }
            }
        }
    }
    StatusCode::OK.into_response()
}

fn contact_name(val: &Value, wa_id: &str) -> Option<String> {
    val["contacts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["wa_id"].as_str() == Some(wa_id))
        .and_then(|c| c.pointer("/profile/name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

async fn handle_message(k: &Arc<Kernel>, wa: &Whatsapp, val: &Value, msg: &Value) -> anyhow::Result<()> {
    let msg_id = msg["id"].as_str().map(str::trim).unwrap_or_default();
    if !msg_id.is_empty() && !k.whatsapp.taken.first(msg_id) {
        return Ok(());
    }
    let from = msg["from"].as_str().map(str::trim).unwrap_or_default();
    if from.is_empty() {
        return Ok(());
    }
    let msg_type = msg["type"].as_str().unwrap_or_default();

    if msg_type == "text" {
        let body = msg.pointer("/text/body").and_then(Value::as_str).unwrap_or_default().trim();
        if let Some(raw_code) = body.strip_prefix("LINK ").or_else(|| body.strip_prefix("link ")).map(str::trim) {
            if let Some(Holder::Person(pid)) = k.channel_links.take(raw_code, CHANNEL, Utc::now()) {
                let name = contact_name(val, from).or_else(|| Some(from.to_string()));
                if bind_account(k, CHANNEL, &pid, Account { account: from.into(), chat: from.into(), name }).await?.is_some() {
                    let _ = wa.send_text(from, LINKED_MSG).await;
                } else {
                    let _ = wa.send_text(from, "This WhatsApp number is already linked to another Magnus user.").await;
                }
            } else {
                let _ = wa.send_text(from, LINK_USED_OR_EXPIRED).await;
            }
            return Ok(());
        }
    }

    let Some(binding) = k.read(|s| s.channels.bound(CHANNEL, from).cloned()).filter(|b| k.person(&b.person).is_some()) else {
        let name = contact_name(val, from);
        let code = k.channel_links.make(Holder::Account(Account { account: from.into(), chat: from.into(), name }), CHANNEL, Utc::now());
        let offer = match k.cfg.server.public_url.as_ref() {
            Some(u) => format!("Link this WhatsApp number to your Magnus account (valid once for 10 minutes):\n{}/#/link/whatsapp?code={code}", u.as_str()),
            None => format!("Link this WhatsApp number in Magnus Settings using claim code: {code}"),
        };
        let _ = wa.send_text(from, &offer).await;
        return Ok(());
    };

    if msg_type == "interactive" {
        let btn_id = msg.pointer("/interactive/button_reply/id").and_then(Value::as_str).unwrap_or_default();
        let (action, item) = if let Some(id) = btn_id.strip_prefix(APPROVE_PREFIX) {
            ("approve", id)
        } else if let Some(id) = btn_id.strip_prefix(REJECT_PREFIX) {
            ("reject", id)
        } else if let Some(rest) = btn_id.strip_prefix(super::ACTION_PREFIX) {
            let Some((act, id)) = rest.rsplit_once(':') else {
                return Ok(());
            };
            (act, id)
        } else {
            return Ok(());
        };
        if action.is_empty() || item.is_empty() {
            return Ok(());
        }
        let Some(sent) = turn::may_decide(k, CHANNEL, &binding, item, None) else {
            let _ = wa.send_text(from, "That approval is no longer open.").await;
            return Ok(());
        };
        let cmd_id = (!msg_id.is_empty()).then(|| format!("whatsapp:{msg_id}"));
        let note = turn::decide_action(k, CHANNEL, &binding, item, action, cmd_id).await?;
        let to = crate::channels::Binding { chat: sent.chat.clone(), ..binding };
        let _ = deliver::settle_one(k, wa, &to, item, &sent.message).await;
        let _ = wa.send_text(from, &note).await;
        return Ok(());
    }

    let Some(person) = k.person(&binding.person) else {
        return Ok(());
    };
    let text = match msg_type {
        "text" => msg.pointer("/text/body").and_then(Value::as_str).unwrap_or_default().to_string(),
        _ => {
            let _ = wa.send_text(from, "Send a text message or use the Approve/Reject buttons.").await;
            return Ok(());
        }
    };
    match intake::take(k, CHANNEL, &person, Incoming { text, from_others: false, uploads: vec![] }).await? {
        Ok(_) => {}
        Err(refused) => {
            let _ = wa.send_text(from, &refused.words()).await;
        }
    }
    Ok(())
}

async fn create_link(State(k): K, Caller(p): Caller) -> ApiResult {
    if settings(&k).is_none() {
        return refuse(StatusCode::CONFLICT, "WhatsApp is not enabled on this server");
    }
    let now = Utc::now();
    let code = k.channel_links.make(Holder::Person(p.id.clone()), CHANNEL, now);
    let expires_at = now + chrono::Duration::minutes(crate::channels::LINK_TOKEN_MINUTES);
    Ok(Json(json!({ "code": code, "instruction": format!("Send 'LINK {code}' to your Magnus WhatsApp number."), "expires_at": expires_at })).into_response())
}

async fn claim(State(k): K, Caller(p): Caller, Json(c): Json<Claim>) -> ApiResult {
    let Some(Holder::Account(a)) = k.channel_links.take(c.code.trim(), CHANNEL, Utc::now()) else {
        return refuse(StatusCode::GONE, "This link expired or was already used. Message Magnus on WhatsApp for a new one.");
    };
    let chat = a.chat.clone();
    if bind_account(&k, CHANNEL, &p.id, a).await?.is_none() {
        return refuse(StatusCode::CONFLICT, "That WhatsApp number is already linked to another user.");
    }
    if let Ok(Some(wa)) = Whatsapp::now(&k) {
        let _ = wa.send_text(&chat, LINKED_MSG).await;
    }
    Ok(Json(json!({ "linked": true })).into_response())
}

async fn unlink(State(k): K, Caller(p): Caller) -> ApiResult {
    unlink_account(&k, CHANNEL, &p.id, "app").await?;
    Ok(Json(json!({ "linked": false })).into_response())
}
