//! HMAC-signed one-click channel decision links (`GET/POST /v1/channels/decide/{token}`).
//!
//! Enables non-interactive channels (such as Email CC) and fallback open links to
//! resolve approvals, grace-window undo/send-now operations, multiple-choice
//! questions, and 1-tap `peer_ask` cards with authenticated `person`, `item_id`,
//! `action`, `command_id`, `expected_revision`, and bounded expiry.
//!
//! `GET` renders a confirmation HTML page (`POST` form) so mail link scanners and
//! anti-virus pre-fetchers never trigger a state mutation. `POST` verifies the
//! constant-time HMAC signature and expiry before executing through [`super::turn::decide_action`].

use super::Binding;
use crate::kernel::Kernel;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Lifetime of a signed one-click channel decision link (24 hours).
const DECIDE_LINK_TTL_SECS: i64 = 24 * 60 * 60;

/// Domain-separation prefix for channel decision HMAC-SHA256 signatures.
const HMAC_DOMAIN: &[u8] = b"magnus channel decide v1\n";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SignedDecision {
    pub person: String,
    pub item: String,
    pub action: String,
    pub label: String,
    pub command_id: String,
    pub expected_revision: u64,
    pub exp: i64,
}

/// Sign a `SignedDecision` using the vault-backed push HMAC key with domain separation.
pub fn sign_token(key: &[u8], claim: &SignedDecision) -> Option<String> {
    let payload = serde_json::to_vec(claim).ok()?;
    let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload);
    let hmac_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut msg = Vec::with_capacity(HMAC_DOMAIN.len() + payload_b64.len());
    msg.extend_from_slice(HMAC_DOMAIN);
    msg.extend_from_slice(payload_b64.as_bytes());
    let sig = ring::hmac::sign(&hmac_key, &msg);
    let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig.as_ref());
    Some(format!("{payload_b64}.{sig_b64}"))
}

/// Verify and decode a signed decision token at `now_unix`.
pub fn verify_token(key: &[u8], token: &str, now_unix: i64) -> Result<SignedDecision, &'static str> {
    let Some((payload_b64, sig_b64)) = token.split_once('.') else {
        return Err("invalid decision link");
    };
    let Ok(sig_bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig_b64) else {
        return Err("invalid decision signature");
    };
    let hmac_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut msg = Vec::with_capacity(HMAC_DOMAIN.len() + payload_b64.len());
    msg.extend_from_slice(HMAC_DOMAIN);
    msg.extend_from_slice(payload_b64.as_bytes());
    if ring::hmac::verify(&hmac_key, &msg, &sig_bytes).is_err() {
        return Err("invalid decision signature");
    }
    let Ok(payload_bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64) else {
        return Err("malformed decision payload");
    };
    let Ok(claim) = serde_json::from_slice::<SignedDecision>(&payload_bytes) else {
        return Err("malformed decision payload");
    };
    if claim.exp < now_unix {
        return Err("this decision link has expired");
    }
    Ok(claim)
}

/// Construct a full signed URL `{public_url}/v1/channels/decide/{token}` when `public_url`
/// and the vault key are available.
pub fn build_url(k: &Kernel, person: &str, item: &str, action: &str, label: &str, expected_revision: u64) -> Option<String> {
    let pub_url = k.cfg.server.public_url.as_ref()?;
    let key = k.push_key().ok()?;
    let now = Utc::now().timestamp();
    let command_id = format!("signed_link:{item}:{action}:{expected_revision}");
    let claim = SignedDecision {
        person: person.to_string(),
        item: item.to_string(),
        action: action.to_string(),
        label: label.to_string(),
        command_id,
        expected_revision,
        exp: now + DECIDE_LINK_TTL_SECS,
    };
    let token = sign_token(&key, &claim)?;
    Some(pub_url.join(&format!("/v1/channels/decide/{token}")))
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

pub fn router() -> Router<Arc<Kernel>> {
    Router::new().route("/v1/channels/decide/{token}", get(confirm_page).post(execute_decision))
}

async fn confirm_page(State(k): State<Arc<Kernel>>, Path(token): Path<String>) -> Response {
    let Ok(key) = k.push_key() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Magnus cannot verify decision links right now.").into_response();
    };
    let claim = match verify_token(&key, &token, Utc::now().timestamp()) {
        Ok(c) => c,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let summary = k.read(|s| s.inbox.items().get(&claim.item).filter(|i| i.person == claim.person).map(|i| i.summary.clone())).unwrap_or_else(|| "Pending Magnus decision".into());
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Magnus Decision</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:48px auto;padding:0 16px;line-height:1.5\">\
         <h1 style=\"font-size:20px\">Confirm Magnus action</h1>\
         <p>{}</p>\
         <form method=\"post\" action=\"/v1/channels/decide/{}\">\
         <button type=\"submit\" style=\"padding:10px 18px;font-size:15px;cursor:pointer\">{}</button>\
         </form></body></html>",
        escape_html(&summary),
        escape_html(&token),
        escape_html(&claim.label),
    );
    ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
}

async fn execute_decision(State(k): State<Arc<Kernel>>, Path(token): Path<String>) -> Response {
    let Ok(key) = k.push_key() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Magnus cannot verify decision links right now.").into_response();
    };
    let claim = match verify_token(&key, &token, Utc::now().timestamp()) {
        Ok(c) => c,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let binding = Binding { person: claim.person.clone(), channel: "signed_link".into(), account: claim.person.clone(), chat: claim.person.clone(), name: None, at: Utc::now() };
    match super::turn::decide_action(&k, "signed_link", &binding, &claim.item, &claim.action, Some(claim.command_id)).await {
        Ok(note) => {
            let html = format!(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Magnus</title></head>\
                 <body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:48px auto;padding:0 16px\">\
                 <h1 style=\"font-size:20px\">{}</h1></body></html>",
                escape_html(&note)
            );
            ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Could not record decision: {e:#}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Ev;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    fn sample_claim(exp: i64) -> SignedDecision {
        SignedDecision {
            person: "mo".into(),
            item: "item_1".into(),
            action: "approve".into(),
            label: "Approve".into(),
            command_id: "signed_link:item_1:approve:0".into(),
            expected_revision: 0,
            exp,
        }
    }

    #[test]
    fn sign_and_verify_token_accepts_valid_and_rejects_tampered_or_expired() {
        let key = b"0123456789abcdef0123456789abcdef";
        let now = 1_700_000_000;
        let tok = sign_token(key, &sample_claim(now + 60)).unwrap();
        let ok = verify_token(key, &tok, now).unwrap();
        assert_eq!(ok.person, "mo");
        assert_eq!(ok.item, "item_1");
        assert_eq!(ok.action, "approve");

        // Wrong key fails
        assert!(verify_token(b"wrong_key_0123456789abcdef012345", &tok, now).is_err());

        // Tampered payload fails
        let (p, sig) = tok.split_once('.').unwrap();
        let tampered = format!("{}A.{sig}", &p[..p.len().saturating_sub(1)]);
        assert!(verify_token(key, &tampered, now).is_err());

        // Expired token fails
        let expired = sign_token(key, &sample_claim(now - 1)).unwrap();
        assert_eq!(verify_token(key, &expired, now).unwrap_err(), "this decision link has expired");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_renders_confirmation_without_mutating_and_post_executes_idempotently() {
        let s = crate::admin_app::tests::server_with("", |_| Router::new()).await;
        let item_id = "item_dl_1";
        s.k.emit(
            "kernel",
            Ev::Item {
                id: item_id.into(),
                item_kind: "question".into(),
                task: None,
                run: None,
                person: "mo".into(),
                summary: "Accept Net 30 terms?".into(),
                details: json!({ "options": ["Net 30", "Net 45"] }),
            },
        )
        .await
        .unwrap();

        let key = s.k.push_key().unwrap();
        let claim = SignedDecision {
            person: "mo".into(),
            item: item_id.into(),
            action: "opt:0".into(),
            label: "Net 30".into(),
            command_id: "signed_link:item_dl_1:opt:0:0".into(),
            expected_revision: 0,
            exp: Utc::now().timestamp() + 300,
        };
        let token = sign_token(&key, &claim).unwrap();
        let app = router().with_state(s.k.clone());

        // 1. Tampered token returns 400.
        let bad_resp = app.clone().oneshot(Request::builder().method("GET").uri("/v1/channels/decide/bad.token").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // 2. GET returns confirmation HTML and does NOT resolve the inbox item.
        let get_resp = app.clone().oneshot(Request::builder().method("GET").uri(format!("/v1/channels/decide/{token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_body = axum::body::to_bytes(get_resp.into_body(), 64 * 1024).await.unwrap();
        let get_html = String::from_utf8_lossy(&get_body);
        assert!(get_html.contains("Accept Net 30 terms?"));
        assert!(get_html.contains("method=\"post\""));
        assert!(s.k.read(|st| st.inbox.items().get(item_id).is_some_and(|i| i.resolution.is_none())), "GET must not mutate item state");

        // 3. POST resolves the item.
        let post_resp = app.clone().oneshot(Request::builder().method("POST").uri(format!("/v1/channels/decide/{token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(post_resp.status(), StatusCode::OK);
        assert!(s.k.read(|st| st.inbox.items().get(item_id).is_some_and(|i| i.resolution.is_some())), "POST must resolve item");

        // 4. Re-POSTing the same link is idempotent (still 200, no error).
        let post2 = app.oneshot(Request::builder().method("POST").uri(format!("/v1/channels/decide/{token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(post2.status(), StatusCode::OK);
        s.done().await;
    }
}
