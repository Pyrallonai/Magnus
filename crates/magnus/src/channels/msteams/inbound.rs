//! Microsoft Teams Bot Framework inbound Activity webhook, Adaptive Card
//! approval callbacks, claim/unlink HTTP endpoints, and @mention reply gating.

use super::verify;
use super::{encode_chat, settings, Msteams, CHANNEL};
use crate::api_error::{refuse, ApiResult};
use crate::channels::driver::{bind_account, by_email, unlink_account};
use crate::channels::intake::{self, Incoming};
use crate::channels::{deliver, outbox, turn, Account, AskedIn, Change, Holder, Verdict};
use crate::events::Ev;
use crate::extract::Caller;
use crate::kernel::Kernel;
use crate::start::{Given, Origin, Start};
use crate::tools::Label;
use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

type K = State<Arc<Kernel>>;

const LINK_OFFER_TEXT: &str = "Magnus does not know which Magnus account is yours yet. Open the link below to connect your Microsoft Teams account (valid once for 10 minutes).";
const CREDENTIAL_REFUSAL: &str =
    "Magnus did not run that request: it looks like it contains a password, key, card, or ID number that must not be posted into a Microsoft Teams channel.";
const LINKED_BY_EMAIL: &str = "You are linked: this Microsoft Teams account is connected to your Magnus account.";
const LINKED_BY_CODE: &str = "You are linked: this Microsoft Teams account is connected. Message Magnus here anytime.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    code: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct ActivityFrom {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "aadObjectId")]
    aad_object_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Conversation {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "conversationType")]
    conversation_type: Option<String>,
    #[serde(default, rename = "tenantId")]
    tenant_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Activity {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default, rename = "serviceUrl")]
    service_url: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    from: ActivityFrom,
    #[serde(default)]
    recipient: Option<ActivityFrom>,
    #[serde(default)]
    conversation: Conversation,
    #[serde(default, rename = "channelData")]
    channel_data: Option<Value>,
}

pub fn router() -> Router<Arc<Kernel>> {
    Router::new()
        .route(super::MESSAGES_PATH, post(messages).layer(DefaultBodyLimit::max(super::MAX_ACTIVITY_BYTES)))
        .route("/v1/channels/msteams/claim", post(claim))
        .route("/v1/channels/msteams", delete(unlink))
}

fn sender_key(from: &ActivityFrom) -> Option<String> {
    let raw = from.aad_object_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).or_else(|| {
        let f = from.id.trim();
        (!f.is_empty()).then_some(f)
    })?;
    Some(raw.to_string())
}

fn strip_mentions(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<at>") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find("</at>") {
            rest = &rest[start + end + 5..];
        } else {
            rest = &rest[start + 4..];
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn resolve_sender(
    k: &Arc<Kernel>,
    ms: &Msteams,
    sender_id: &str,
    chat: &str,
    email: Option<&str>,
    name: Option<String>,
    reply_to: &str,
) -> Result<Option<crate::channels::Binding>> {
    if let Some(b) = k.read(|s| s.channels.bound(CHANNEL, sender_id).cloned()).filter(|b| k.person(&b.person).is_some()) {
        return Ok(Some(b));
    }
    if let Some(pid) = email.and_then(|e| by_email(k, e)) {
        if let Some(b) = bind_account(k, CHANNEL, &pid, Account { account: sender_id.into(), chat: chat.into(), name: name.clone() }).await? {
            let _ = ms.post_activity(chat, Some(reply_to), json!({ "type": "message", "text": LINKED_BY_EMAIL })).await;
            return Ok(Some(b));
        }
    }
    let code = k.channel_links.make(Holder::Account(Account { account: sender_id.into(), chat: chat.into(), name }), CHANNEL, Utc::now());
    let msg = match k.cfg.server.public_url.as_ref() {
        Some(u) => format!("{LINK_OFFER_TEXT}\n\n{}/#/link/msteams?code={code}", u.as_str()),
        None => format!("{LINK_OFFER_TEXT}\n\nClaim code: {code}"),
    };
    let _ = ms.post_activity(chat, Some(reply_to), json!({ "type": "message", "text": msg })).await;
    Ok(None)
}

async fn handle_card_action(k: &Arc<Kernel>, ms: &Msteams, act: &Activity, chat: &str, sender_id: &str) -> Result<()> {
    let Some(val) = &act.value else { return Ok(()) };
    let action = val["magnus_action"].as_str().map(str::trim).unwrap_or_default();
    let item = val["item"].as_str().map(str::trim).unwrap_or_default();
    let valid_action = matches!(action, "approve" | "reject" | "always" | "answer" | "decline")
        || action.starts_with("grace_cancel:")
        || action.starts_with("grace_send_now:")
        || action.starts_with("opt:");
    if !valid_action || item.is_empty() {
        return Ok(());
    }
    let Some(b) = k.read(|s| s.channels.bound(CHANNEL, sender_id).cloned()).filter(|b| k.person(&b.person).is_some()) else {
        return Ok(());
    };
    let reply_id = act.id.trim();
    let Some(sent) = turn::may_decide(k, CHANNEL, &b, item, None) else {
        let _ = ms.post_activity(chat, Some(reply_id), json!({ "type": "message", "text": "That approval is no longer open." })).await;
        return Ok(());
    };
    let cmd_id = (!reply_id.is_empty()).then(|| format!("msteams:{reply_id}"));
    let note = turn::decide_action(k, CHANNEL, &b, item, action, cmd_id).await?;
    let to = crate::channels::Binding { chat: sent.chat.clone(), ..b };
    let _ = deliver::settle_one(k, ms, &to, item, &sent.message).await;
    let _ = ms.post_activity(chat, Some(reply_id), json!({ "type": "message", "text": note })).await;
    Ok(())
}

async fn messages(State(k): K, headers: HeaderMap, body: Bytes) -> Response {
    let Some(cfg) = settings(&k).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(e) = verify::verify_jwt(&cfg, &k.msteams.jwks, &headers, Utc::now().timestamp()).await {
        tracing::info!("msteams: rejected JWT: {e:#}");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(act) = serde_json::from_slice::<Activity>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(service_url) = verify::validate_service_url(&cfg, &act.service_url) else {
        tracing::info!("msteams: refused untrusted serviceUrl {:?}", act.service_url);
        return StatusCode::BAD_REQUEST.into_response();
    };
    let conv_id = act.conversation.id.trim();
    if act.kind != "message" || conv_id.is_empty() {
        return StatusCode::OK.into_response();
    }
    let Some(sender_id) = sender_key(&act.from) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if act.recipient.as_ref().is_some_and(|r| r.id == act.from.id) {
        return StatusCode::OK.into_response();
    }
    let Ok(Some(ms)) = Msteams::now(&k) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !act.id.trim().is_empty() && !k.msteams.taken.first(act.id.trim()) {
        return StatusCode::OK.into_response();
    }
    let encoded_chat = encode_chat(&service_url, conv_id);

    if act.value.as_ref().is_some_and(|v| v.get("magnus_action").is_some()) {
        if let Err(e) = handle_card_action(&k, &ms, &act, &encoded_chat, &sender_id).await {
            tracing::warn!("msteams: card action failed: {e:#}");
        }
        return StatusCode::OK.into_response();
    }

    let sender_name = act.from.name.clone().filter(|n| !n.trim().is_empty());
    let Ok(Some(binding)) = resolve_sender(&k, &ms, &sender_id, &encoded_chat, act.from.email.as_deref(), sender_name, &act.id).await else {
        return StatusCode::OK.into_response();
    };
    let Some(person) = k.person(&binding.person) else {
        return StatusCode::OK.into_response();
    };

    let raw_text = act.text.as_deref().unwrap_or_default();
    let cleaned = strip_mentions(raw_text);
    let conv_type = act.conversation.conversation_type.as_deref().unwrap_or("personal");

    if conv_type == "personal" || conv_type.is_empty() {
        match intake::take(&k, CHANNEL, &person, Incoming { text: cleaned, from_others: false, uploads: vec![] }).await {
            Ok(Ok(_)) => {}
            Ok(Err(refused)) => {
                let _ = ms.post_activity(&encoded_chat, Some(&act.id), json!({ "type": "message", "text": refused.words() })).await;
            }
            Err(e) => tracing::warn!("msteams: DM intake error: {e:#}"),
        }
        return StatusCode::OK.into_response();
    }

    if cleaned.is_empty() {
        let _ = ms.post_activity(&encoded_chat, Some(&act.id), json!({ "type": "message", "text": intake::EMPTY })).await;
        return StatusCode::OK.into_response();
    }
    if let Some(why) = crate::compartment::query_gate::scrub_check(&cleaned) {
        tracing::info!("msteams: channel mention from {} refused: {why}", person.id);
        let _ = ms.post_activity(&encoded_chat, Some(&act.id), json!({ "type": "message", "text": CREDENTIAL_REFUSAL })).await;
        return StatusCode::OK.into_response();
    }

    let prompt = format!("{cleaned}\n\n(Asked in a shared Microsoft Teams conversation. Do not include private emails, files, or remembered facts in shared channel output.)");
    let given = Given { label: Some(Label { untrusted: true, private: false }), ..Default::default() };
    let Ok(mut ready) = k.admit(Start::new(&person.id, prompt, Origin::Request { by: person.id.clone() }).given(given)).await else {
        let _ = ms.post_activity(&encoded_chat, Some(&act.id), json!({ "type": "message", "text": intake::NOT_TAKEN })).await;
        return StatusCode::OK.into_response();
    };
    let workspace = act
        .conversation
        .tenant_id
        .clone()
        .or_else(|| act.channel_data.as_ref().and_then(|d| d.pointer("/tenant/id").and_then(Value::as_str).map(String::from)))
        .unwrap_or_else(|| "msteams".into());
    let asked = Change::Asked {
        person: person.id.clone(),
        channel: CHANNEL.into(),
        task: ready.task.clone(),
        workspace: workspace.clone(),
        chat: encoded_chat.clone(),
        thread: conv_id.to_string(),
    };
    let by = ready.by().to_string();
    ready.after(&by, Ev::Channel(asked));
    match k.go(ready).await {
        Ok((task_id, _)) => {
            let _ = k.bind_channel_origin_to_work(&person.id, CHANNEL, Some(&workspace), Some(&encoded_chat), conv_id, &task_id).await;
        }
        Err(e) => tracing::warn!("msteams: mention task failed: {e:#}"),
    }
    StatusCode::OK.into_response()
}

pub async fn sweep_asked(k: &Arc<Kernel>, ms: &Msteams, now: DateTime<Utc>) {
    for (task, a) in k.read(|s| s.channels.waiting(CHANNEL)) {
        let Some(run) = k.read(|s| s.tasks.get(&task).and_then(|t| s.runs.get(&t.run_id)).cloned()) else {
            continue;
        };
        if !run.status.terminal() {
            continue;
        }
        if let Err(e) = answer_asked(k, ms, &task, &a, &run, now).await {
            tracing::warn!("msteams: answer for {task} not sent: {e:#}");
        }
    }
}

async fn answer_asked(k: &Arc<Kernel>, ms: &Msteams, task: &str, a: &AskedIn, run: &crate::state::Run, now: DateTime<Utc>) -> Result<()> {
    let replied = |posted: bool, why: Option<String>| Change::Replied { person: a.person.clone(), channel: CHANNEL.into(), task: task.into(), posted, why };
    let Some(binding) = k.read(|s| s.channels.binding_of(&a.person, CHANNEL).cloned()) else {
        return k.emit(&format!("channel:{CHANNEL}"), Ev::Channel(replied(false, Some("no longer linked".into())))).await.map(|_| ());
    };
    let key = outbox::answer_key(task);
    if let Some(why) = k.read(|s| s.channels.outbox.of(&a.person, CHANNEL, &key).and_then(|m| m.gave_up.clone())) {
        return k.emit(&format!("channel:{CHANNEL}"), Ev::Channel(replied(false, Some(why)))).await.map(|_| ());
    }
    if !outbox::due(k, &a.person, CHANNEL, &key, now) {
        return Ok(());
    }
    let summary = crate::shared::reply::reply_summary(run);
    let verdict = match &a.verdict {
        Some(v) => v.clone(),
        None => match crate::channels::driver::release_gate(k, run, task, &summary).await {
            crate::shared::post_check::Gate::Post => Verdict { post: true, why: None, scrub_flagged: false },
            crate::shared::post_check::Gate::Hold { why, scrub_flagged } => Verdict { post: false, why: Some(why), scrub_flagged },
        },
    };
    if a.verdict.is_none() {
        let c = Change::Checked { channel: CHANNEL.into(), task: task.into(), post: verdict.post, why: verdict.why.clone(), scrub_flagged: verdict.scrub_flagged };
        k.emit(&format!("channel:{CHANNEL}"), Ev::Channel(c)).await?;
    }
    let (to_chat, text) = if verdict.post {
        (a.chat.as_str(), summary)
    } else if binding.chat == a.chat {
        (a.chat.as_str(), "This answer used private data and was kept in your Magnus app.".into())
    } else if verdict.scrub_flagged {
        (binding.chat.as_str(), "Your answer was held because it may contain a credential. Open the Magnus app to read it.".into())
    } else {
        let why = verdict.why.as_deref().unwrap_or("it used private context");
        (binding.chat.as_str(), format!("Sent only to you because {why}:\n\n{summary}"))
    };
    let tell = outbox::Tell { summary: "Magnus could not post your Microsoft Teams answer. Open the task in the Magnus app.".into(), task: Some(task.into()) };
    match outbox::send(k, ms, &binding, Some(to_chat), &key, &text, now, Some(tell)).await? {
        outbox::Sent::Done => k.emit(&format!("channel:{CHANNEL}"), Ev::Channel(replied(verdict.post, verdict.why))).await.map(|_| ()),
        outbox::Sent::Waiting => Ok(()),
        outbox::Sent::GaveUp(why) => k.emit(&format!("channel:{CHANNEL}"), Ev::Channel(replied(false, Some(why)))).await.map(|_| ()),
    }
}

async fn claim(State(k): K, Caller(p): Caller, Json(c): Json<Claim>) -> ApiResult {
    let Some(Holder::Account(a)) = k.channel_links.take(c.code.trim(), CHANNEL, Utc::now()) else {
        return refuse(StatusCode::GONE, "This link expired or was already used. Message Magnus in Microsoft Teams for a new one.");
    };
    let chat = a.chat.clone();
    if bind_account(&k, CHANNEL, &p.id, a).await?.is_none() {
        return refuse(StatusCode::CONFLICT, "That Microsoft Teams account is already linked to another user.");
    }
    if let Ok(Some(ms)) = Msteams::now(&k) {
        let _ = ms.post_activity(&chat, None, json!({ "type": "message", "text": LINKED_BY_CODE })).await;
    }
    Ok(Json(json!({ "linked": true })).into_response())
}

async fn unlink(State(k): K, Caller(p): Caller) -> ApiResult {
    unlink_account(&k, CHANNEL, &p.id, "app").await?;
    Ok(Json(json!({ "linked": false })).into_response())
}
