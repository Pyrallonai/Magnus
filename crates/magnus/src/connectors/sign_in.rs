//! A person's own sign-in to an app, made here: registration (RFC 7591),
//! the authorization code with PKCE, the answer's checks, and the tokens
//! kept in the vault.

use super::sign_in_target::{sign_in_target, SignInTarget};
use super::{BACKOFF_FIRST_SECS, KNOWN_POLL, KNOWN_WAIT, PENDING_FOR, PROBE_WAIT, RETRY_AFTER_MOST};
use crate::config::Connector;
use crate::egress_client::Egress;
use crate::kernel::Kernel;
use crate::oauth::{challenge, loopback, random};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Where every Microsoft sign-in's authorize endpoint lives, whatever its
/// authority (`common`, `organizations`, `consumers` or one tenant).
const MICROSOFT_SIGN_IN: &str = "https://login.microsoftonline.com/";
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A sign-in waiting for its code.
pub(crate) struct Pending {
    pub(crate) app: String,
    /// The account it is for: the sign-in becomes theirs alone. Kept as
    /// the account, owner and slot apart, and never read back from a key.
    pub(crate) account: super::AccountRef,
    pub(crate) verifier: String,
    pub(crate) redirect_uri: String,
    pub(crate) client: Client,
    /// The authorization server this sign-in went to, and whether it says
    /// so in its answer (RFC 9207): an answer from another one is refused.
    pub(crate) issuer: String,
    pub(crate) iss_required: bool,
    /// Whether this sign-in sent a PKCE challenge. The verifier is sent
    /// back only then.
    pub(crate) pkce: bool,
    /// The vault name of the registered client this sign-in used again,
    /// forgotten if the token endpoint no longer knows it.
    pub(crate) kept: Option<String>,
    /// Where this server's callback hands the answer on to, for a sign-in
    /// whose redirect is that callback (`client_metadata`): the address
    /// the desktop app or the browser started it from.
    pub(crate) hand_on: Option<String>,
    /// A per-store app's sign-in: the store it went to, whose answer must
    /// come back signed by the provider (`store`), and whether it has.
    pub(crate) store: Option<String>,
    /// Companion apps of the same provider and issuer granted in this one sign-in.
    pub(crate) also: Vec<String>,
    pub(crate) signed_code: Option<String>,
    pub(crate) at: Instant,
}

/// Where tokens come from, and who Magnus is there. Kept with the tokens.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Client {
    pub(crate) token_endpoint: String,
    #[serde(default)]
    pub(crate) revocation_endpoint: Option<String>,
    pub(crate) client_id: String,
    #[serde(default)]
    pub(crate) client_secret: Option<String>,
    pub(crate) resource: String,
    /// The catalog provider whose client the relay holds, for a sign-in made through it: refreshed and revoked there.
    #[serde(default)]
    pub(crate) relay: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Tokens {
    pub(crate) access_token: String,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    pub(crate) expires_at: Option<i64>,
    /// Seconds an access token lasts, as last said: kept for a refresh
    /// answer that does not say (expires_in is only recommended).
    #[serde(default)]
    pub(crate) lifetime: Option<i64>,
    pub(crate) client: Client,
    /// When the person signed in (Unix seconds).
    #[serde(default)]
    pub(crate) connected_at: Option<i64>,
    /// The account they signed in as, where the app's answer names it.
    #[serde(default)]
    pub(crate) account: Option<String>,
    /// The app refused to refresh it: the person signed Magnus out there, or
    /// the sign-in expired. It stays until they sign in again or disconnect,
    /// and is not tried again meanwhile (connectors spec, Lifecycle).
    #[serde(default)]
    pub(crate) lapsed: bool,
    /// Access the app asked for that this sign-in does not hold (its
    /// step-up challenge): the next sign-in asks for it too.
    #[serde(default)]
    pub(crate) wants: Vec<String>,
    /// A per-store app's store host, from the sign-in: the one host its
    /// calls reach (`brokered::hosts_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) store: Option<String>,
    /// Opaque subject reference (`subj_<hex>` or unique `conn_<uuid>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subject_ref: Option<String>,
    /// Raw provider subject (issuer + tenant + sub) for identity verification on refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_subject: Option<String>,
    /// True only when the provider supplied a stable subject (including tenant).
    #[serde(default)]
    pub(crate) subject_inherited_ok: bool,
    /// Nonsecret version tag rotated on verified refresh and new sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credential_version: Option<String>,
    /// Monotonic connection generation stamped at two-phase sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection_generation: Option<u64>,
}

/// The account a sign-in's answer names, from its ID token's claims, for
/// the person to see which account they connected (not for any decision:
/// the token came straight from the app's token endpoint).
pub(crate) fn account_of(answer: &Value) -> Option<String> {
    use base64::Engine;
    if let Some(claims) = answer["id_token"].as_str().and_then(|t| t.split('.').nth(1)) {
        if let Ok(raw) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(claims.trim_end_matches('=')) {
            if let Ok(c) = serde_json::from_slice::<Value>(&raw) {
                if let Some(named) = ["email", "preferred_username", "name"].iter().find_map(|k| c[*k].as_str().map(String::from)) {
                    return Some(named);
                }
            }
        }
    }
    // Slack names the person and the workspace on the token answer, and
    // sends no ID token unless identity scopes were asked for.
    let (user, ws_id, ws_name) = slack_ids(answer);
    let org = ws_name.or(ws_id);
    match (user, org) {
        (Some(u), Some(t)) => Some(format!("{u} in {t}")),
        (Some(u), None) => Some(u.to_string()),
        (None, Some(t)) => Some(t.to_string()),
        _ => None,
    }
}

/// Slack's user id, workspace id and workspace name from its OAuth token answer.
pub(crate) fn slack_ids(answer: &Value) -> (Option<&str>, Option<&str>, Option<&str>) {
    let user = answer["authed_user"]["id"].as_str().filter(|s| !s.is_empty());
    let ws = &answer["team"];
    (user, ws["id"].as_str().filter(|s| !s.is_empty()), ws["name"].as_str().filter(|s| !s.is_empty()))
}

/// What a token answer granted. A Slack install that also has a bot token
/// puts that at the top and the person's under `authed_user`; the person
/// is who Magnus acts as, so the user token is the one kept. An answer
/// with `ok: false` (Slack's refusals are HTTP 200) is an error.
pub(crate) struct Grant {
    pub(crate) access: String,
    pub(crate) refresh: Option<String>,
    pub(crate) expires: Option<i64>,
    pub(crate) account: Option<String>,
    pub(crate) identity: super::generation::ProviderIdentity,
}

pub(crate) fn granted(v: &Value) -> Result<Grant, String> {
    if v["ok"] == false {
        return Err(format!("the sign-in was refused ({})", v["error"].as_str().unwrap_or("no reason given")));
    }
    let user = &v["authed_user"];
    let as_user = v["token_type"].as_str() == Some("bot") && user["access_token"].as_str().is_some();
    let access = if as_user { user["access_token"].as_str() } else { v["access_token"].as_str() };
    let Some(access) = access else { return Err("the sign-in returned no access token".into()) };
    let refresh = if as_user { user["refresh_token"].as_str().or(v["refresh_token"].as_str()) } else { v["refresh_token"].as_str() };
    let expires = if as_user { user["expires_in"].as_i64().or(v["expires_in"].as_i64()) } else { v["expires_in"].as_i64() };
    Ok(Grant { access: access.to_string(), refresh: refresh.map(str::to_string), expires, account: account_of(v), identity: super::generation::extract_provider_identity(v, None) })
}

/// A new sign-in's tokens, from what its token answer granted.
pub(crate) fn fresh_tokens(g: Grant, client: Client) -> Tokens {
    let now = chrono::Utc::now().timestamp();
    Tokens {
        access_token: g.access,
        refresh_token: g.refresh,
        expires_at: g.expires.map(|s| now.saturating_add(s)),
        lifetime: g.expires,
        client,
        connected_at: Some(now),
        account: g.account,
        lapsed: false,
        wants: vec![],
        store: None,
        subject_ref: Some(g.identity.subject_ref),
        provider_subject: g.identity.provider_subject,
        subject_inherited_ok: g.identity.inherited_ok,
        credential_version: Some(super::generation::new_credential_version()),
        connection_generation: None,
    }
}

/// Slack says a refresh token is dead with HTTP 200 and `ok: false`. Those
/// end the sign-in; a limit or a blip does not.
pub(crate) fn dead_token(v: &Value) -> bool {
    v["ok"] == false && matches!(v["error"].as_str(), Some("invalid_refresh_token" | "invalid_grant" | "token_revoked" | "invalid_auth" | "token_expired" | "account_inactive"))
}

/// The sign-ins waiting for their code, by their state: the server's own,
/// kept on the kernel.
#[derive(Default)]
pub(crate) struct SignIns(Mutex<HashMap<String, Pending>>);

impl SignIns {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keep a sign-in until its code comes back, dropping any left
    /// unfinished too long and bounding total pending entries.
    pub(super) fn wait(&self, state: String, p: Pending) {
        self.wait_capped(state, p, super::MAX_PENDING_SIGN_INS);
    }

    pub(crate) fn wait_capped(&self, state: String, p: Pending, max: usize) {
        let mut m = self.lock();
        m.retain(|_, x| x.at.elapsed() < PENDING_FOR);
        if !m.contains_key(&state) && m.len() >= max {
            if let Some(oldest) = m.iter().min_by_key(|(_, x)| x.at).map(|(k, _)| k.clone()) {
                m.remove(&oldest);
            }
        }
        m.insert(state, p);
    }

    /// The sign-in `state` names, taken only by the person who started it,
    /// for the app they started it for: anyone else's attempt leaves it
    /// waiting for them. None, too, once it is older than `PENDING_FOR`.
    fn take(&self, state: &str, app: &str, person: &str) -> Option<Pending> {
        let mut m = self.lock();
        let caller = super::SignInOwner::of_key(person);
        let p = match m.get(state) {
            Some(p) if p.app == app && p.account.owner == caller => m.remove(state),
            _ => None,
        };
        p.filter(|p| p.at.elapsed() < PENDING_FOR)
    }

    /// Where the answer to the waiting sign-in `state` is handed on to, if
    /// it came back to this server's callback. It stays waiting: the
    /// person's own session finishes it there.
    pub(crate) fn hand_on(&self, state: &str) -> Option<String> {
        self.lock().get(state).filter(|p| p.at.elapsed() < PENDING_FOR).and_then(|p| p.hand_on.clone())
    }

    /// The store a waiting per-store sign-in went to, and the secret its
    /// answer is signed with, to check the answer at this server's
    /// callback before it is handed on.
    pub(crate) fn store_of(&self, state: &str) -> Option<(String, Option<String>)> {
        self.lock().get(state).filter(|p| p.at.elapsed() < PENDING_FOR).and_then(|p| p.store.clone().map(|s| (s, p.client.client_secret.clone())))
    }

    /// The provider signed the answer to `state` with `code`: only that
    /// code may finish it, set once from the verified callback.
    pub(crate) fn mark_signed(&self, state: &str, code: &str) {
        if code.is_empty() {
            return;
        }
        if let Some(p) = self.lock().get_mut(state) {
            if p.signed_code.is_none() {
                p.signed_code = Some(code.to_string());
            }
        }
    }

    /// Whether `state` is a Slack sign-in still waiting, started with the
    /// registered https redirect. It stays: the desktop finishes it.
    pub(crate) fn slack_open(&self, state: &str, callback: &str) -> bool {
        self.lock().get(state).is_some_and(|p| p.app == "slack" && p.redirect_uri == callback && p.at.elapsed() < PENDING_FOR)
    }
}

/// A provider's answer to a sign-in, as its browser brought it back to
/// this server, to be handed on to where the sign-in was started.
pub(crate) struct Answer<'a> {
    pub(crate) state: &'a str,
    pub(crate) code: Option<&'a str>,
    pub(crate) iss: Option<&'a str>,
    pub(crate) error: Option<&'a str>,
    pub(crate) error_description: Option<&'a str>,
}

impl Answer<'_> {
    /// `base` with only this answer in its query. The code is not written
    /// anywhere else.
    pub(crate) fn at(&self, base: &str) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        let fields = [("code", self.code), ("state", Some(self.state)), ("iss", self.iss), ("error", self.error), ("error_description", self.error_description)];
        for (k, v) in fields {
            if let Some(v) = v.filter(|s| !s.is_empty()) {
                q.append_pair(k, v);
            }
        }
        format!("{base}?{}", q.finish())
    }
}

/// The browser sent on to `location`, which carries a code: kept by no
/// cache, and told to no page it loads.
pub(crate) fn send_on(location: &str) -> axum::response::Response {
    use axum::http::{header, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    let Ok(to) = HeaderValue::from_str(location) else { return StatusCode::NOT_FOUND.into_response() };
    let mut r = axum::response::Response::new(axum::body::Body::empty());
    *r.status_mut() = StatusCode::FOUND;
    r.headers_mut().insert(header::LOCATION, to);
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    r
}

/// What a sign-in's address asks of the authorization server.
pub(crate) struct Authorize<'a> {
    pub(crate) endpoint: &'a str,
    pub(crate) redirect_uri: &'a str,
    pub(crate) state: &'a str,
    /// The PKCE verifier, when the sign-in sends a challenge (RFC 7636).
    pub(crate) verifier: Option<&'a str>,
    /// The resource indicator (RFC 8707); empty for none.
    pub(crate) resource: &'a str,
    pub(crate) scopes: &'a [String],
}

/// The scopes a sign-in asks for: exactly what the app's manifest names,
/// where it names any, else what its metadata lists; and the more access
/// the app asked of this person's sign-in.
pub(crate) fn scopes_asked(manifest: &[String], listed: &[String], wanted: &[String]) -> Vec<String> {
    let mut scopes = if manifest.is_empty() { listed.to_vec() } else { manifest.to_vec() };
    for w in wanted {
        if !scopes.contains(w) {
            scopes.push(w.clone());
        }
    }
    scopes
}

pub(crate) fn check_authorize_endpoint(endpoint: &str, allow_private: bool) -> Result<url::Url> {
    let u = url::Url::parse(endpoint).map_err(|e| anyhow!("invalid authorization endpoint {endpoint:?}: {e}"))?;
    if u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() || u.fragment().is_some() {
        bail!("unsafe authorization endpoint {endpoint:?}");
    }
    if u.scheme() != "https" && !(u.scheme() == "http" && allow_private) {
        bail!("the authorization server's endpoint must be https");
    }
    Ok(u)
}

/// The address the person's browser opens to sign in, for `client_id`.
pub(crate) fn authorize_url(a: &Authorize, client_id: &str) -> Result<url::Url> {
    let mut u = url::Url::parse(a.endpoint)?;
    if !matches!(u.scheme(), "https" | "http") || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() || u.fragment().is_some() {
        bail!("unsafe authorization endpoint");
    }
    let mut q = u.query_pairs_mut();
    q.append_pair("response_type", "code").append_pair("client_id", client_id).append_pair("redirect_uri", a.redirect_uri).append_pair("state", a.state);
    if let Some(v) = a.verifier {
        q.append_pair("code_challenge", &challenge(v)).append_pair("code_challenge_method", "S256");
    }
    if !a.resource.is_empty() {
        q.append_pair("resource", a.resource);
    }
    if !a.scopes.is_empty() {
        q.append_pair("scope", &a.scopes.join(" "));
    }
    // Google and Microsoft otherwise sign in with the account the browser
    // already has: someone with a work and a personal account must get to
    // pick one, or add another. Google also asks for consent, the only way
    // it gives a refresh token that lasts (with offline access).
    if a.endpoint.starts_with("https://accounts.google.com/") {
        q.append_pair("access_type", "offline").append_pair("prompt", "select_account consent");
    }
    if a.endpoint.starts_with(MICROSOFT_SIGN_IN) {
        q.append_pair("prompt", "select_account");
    }
    drop(q);
    Ok(u)
}

/// The answer must come from the server the sign-in went to (RFC 9207):
/// otherwise the code and verifier would go to this one's token endpoint
/// for another server's code (a mix-up). A server that says it names
/// itself must have.
pub(crate) fn check_answer_issuer(iss: Option<&str>, issuer: &str, required: bool) -> Result<()> {
    match iss {
        Some(i) if !crate::issuers::same(i, issuer) => bail!("the sign-in was answered by {i}, not {issuer}; start again"),
        None if required => bail!("{issuer} says it names itself in its answer, and this answer names no one; start again"),
        _ => Ok(()),
    }
}

/// The token request for a sign-in's code: the verifier only when the
/// sign-in sent a challenge, the resource only when there is one, and the
/// client's secret only when it has one.
pub(crate) fn token_form(code: &str, p: &Pending) -> Vec<(&'static str, String)> {
    let c = &p.client;
    let mut form = vec![("grant_type", "authorization_code".to_string()), ("code", code.to_string()), ("redirect_uri", p.redirect_uri.clone()), ("client_id", c.client_id.clone())];
    if p.pkce {
        form.push(("code_verifier", p.verifier.clone()));
    }
    if !c.resource.is_empty() {
        form.push(("resource", c.resource.clone()));
    }
    if let Some(s) = &c.client_secret {
        form.push(("client_secret", s.clone()));
    }
    form
}

/// How long a refused registration waits before trying again: what the server's `Retry-After` asks,
/// capped (the seconds form; a date falls back to the backoff), else 1 s, 2 s, 4 s. The sign-in is interactive, so the waits stay short.
pub(crate) fn registration_backoff(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    if let Some(s) = headers.get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()) {
        return Duration::from_secs(s).min(RETRY_AFTER_MOST);
    }
    Duration::from_secs(BACKOFF_FIRST_SECS << attempt.min(2))
}

/// A provider may not know a client it registered a moment ago: GitLab.com answered the sign-in address built from one with
/// 401 invalid_client, "The requested OAuth 2.0 Client does not exist" (master run 42105845733, #170), and the person would land
/// on that error. After registering, the address is handed out once the provider's sign-in answers it with anything else, asked
/// every quarter second for ten seconds at most in all, however slowly it answers (how long the person may wait for the sign-in
/// page); then it is handed out as it is. Redirects are not followed: the answer is the provider's own.
pub(crate) async fn until_client_known(e: &Egress, authorize: &str) {
    let known = async {
        while unknown(e, authorize).await {
            tokio::time::sleep(KNOWN_POLL).await;
        }
    };
    let _ = tokio::time::timeout(KNOWN_WAIT, known).await;
}

/// A probe of the provider's sign-in page: checked and pinned like every
/// address the app names, no redirect followed, and quick.
async fn probe(e: &Egress, authorize: &str) -> Result<reqwest::Response> {
    e.waiting(PROBE_WAIT).send(reqwest::Method::GET, authorize, |r| r).await
}

/// The provider's sign-in says it does not know the client (401
/// invalid_client, as GitLab.com answers).
pub(crate) async fn unknown(e: &Egress, authorize: &str) -> bool {
    match probe(e, authorize).await {
        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => crate::egress_client::read_prefix_text(r, super::MAX_PROBE_RESPONSE_BYTES).await.contains("invalid_client"),
        _ => false,
    }
}

/// The provider's sign-in says it does not know the client: a 400 or 401
/// whose answer names the client, as GitLab.com answers 401 invalid_client
/// before anyone signs in and Cloudflare's provider library answers
/// invalid_request "Invalid client_id". A 429, a 403 or a server error says
/// nothing about the client, and the kept one stays (review of #215).
/// Redirects are not followed.
pub(crate) async fn refused(e: &Egress, authorize: &str) -> bool {
    match probe(e, authorize).await {
        Ok(r) if matches!(r.status().as_u16(), 400 | 401) => crate::egress_client::read_prefix_text(r, super::MAX_PROBE_RESPONSE_BYTES).await.to_lowercase().contains("client"),
        _ => false,
    }
}

/// Where the client Magnus registered at `registration` for a redirect is
/// kept. Any port on a loopback IP address is the same redirect (RFC 8252
/// §7.3; GitLab.com's Doorkeeper and Cloudflare's provider library match it
/// so), so one client serves every sign-in from the person's computer.
/// `localhost` is a name, matched exactly.
pub(crate) fn registered_client_name(registration: &str, redirect_uri: &str) -> String {
    let redirect = match url::Url::parse(redirect_uri) {
        Ok(mut u) if u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "[::1]")) => {
            let _ = u.set_port(None);
            u.to_string()
        }
        _ => redirect_uri.to_string(),
    };
    format!("registered_client {registration} {redirect}")
}

/// A registration request (RFC 7591) to the address the app's
/// authorization server names: checked and pinned, no redirect followed.
pub(crate) async fn registration_request(e: &Egress, registration: &str, body: &Value) -> Result<reqwest::Response> {
    e.send(reqwest::Method::POST, registration, |r| r.json(body)).await
}

impl Kernel {
    /// Register Magnus at an authorization server for a redirect address
    /// (RFC 7591), and keep the client under `name` for later sign-ins. A
    /// throttled or failing server (429, 5xx) is tried again, briefly: a
    /// provider under load refused a sign-in that a wait would save (#315).
    pub(crate) async fn register_client(&self, name: &str, registration: &str, redirect_uri: &str) -> Result<(String, Option<String>)> {
        let body = json!({
            "client_name": "Magnus", "redirect_uris": [redirect_uri], "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"], "token_endpoint_auth_method": "none"
        });
        let mut last = String::new();
        for attempt in 0..3 {
            let r = registration_request(&self.app_egress(), registration, &body).await?;
            if r.status().is_success() {
                let v: Value = crate::egress_client::read_bounded_json(r, super::MAX_OAUTH_RESPONSE_BYTES).await?;
                let id = v["client_id"].as_str().ok_or_else(|| anyhow!("registration returned no client id"))?.to_string();
                let secret = v["client_secret"].as_str().map(String::from);
                self.vault.put(name, &json!({ "client_id": id, "client_secret": secret }).to_string())?;
                return Ok((id, secret));
            }
            last = format!("HTTP {}", r.status());
            let retryable = r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS || r.status().is_server_error();
            if !retryable || attempt == 2 {
                break;
            }
            tracing::warn!("registration for {name} refused with {last}; trying again");
            tokio::time::sleep(registration_backoff(r.headers(), attempt)).await;
        }
        bail!("the app's authorization server refused to register Magnus: {last}");
    }

    /// Start signing in to an app: register if needed, and return the
    /// address to open in the person's browser.
    pub async fn connector_sign_in(&self, c: &Connector, person: &str, redirect_uri: &str) -> Result<(String, String)> {
        self.connector_sign_in_with(c, &[], &super::AccountRef::primary(person), redirect_uri).await
    }

    /// Start signing in to `c` and optional companion `also` apps sharing the same provider and issuer.
    pub(crate) async fn connector_sign_in_with(&self, c: &Connector, also: &[Connector], account: &super::AccountRef, redirect_uri: &str) -> Result<(String, String)> {
        // A per-store app signs in at the store, the one connected before
        // unless the person names another (`store_sign_in`).
        if c.store_domain.is_some() {
            return self.store_sign_in(c, account, redirect_uri, None).await;
        }
        // A confidential client the relay holds: the redirect is the relay's callback, whatever the app sent.
        if let Some(s) = self.via_relay(c) {
            return self.relay_sign_in(c, also, account, s).await;
        }
        // A fixed redirect is the desktop's; a browser's comes back to this
        // server where the provider's client lists that address.
        if let Some(fixed) = &c.redirect_uri {
            if redirect_uri != fixed && !self.is_web_return(c, redirect_uri) {
                bail!("sign in to {} from the Magnus app on this computer", c.title.as_deref().unwrap_or(&c.name));
            }
        }
        // A loopback address, the app's one registered https address on this
        // server (Slack's), or, from a browser, this server's own return
        // address. The token exchange repeats whichever was sent here.
        if loopback(redirect_uri).is_err() && c.redirect_uri.as_deref() != Some(redirect_uri) && !self.is_web_return(c, redirect_uri) {
            loopback(redirect_uri)?;
        }
        let egress = self.app_egress();
        let SignInTarget { asm, scopes, issuer, resource } = sign_in_target(&egress, c).await?;
        let s = |k: &str| asm[k].as_str().map(String::from);
        let (Some(authorize), Some(token)) = (s("authorization_endpoint"), s("token_endpoint")) else {
            bail!("the app's authorization server names no authorization or token endpoint")
        };
        check_authorize_endpoint(&authorize, self.cfg.web.allow_private_networks)?;
        if c.pkce && asm["code_challenge_methods_supported"].as_array().is_some_and(|m| !m.iter().any(|x| x == "S256")) {
            bail!("the app's authorization server does not support PKCE (S256), which MCP requires");
        }
        // A catalog connector signs in through Alpha Vector's own client
        // with its provider, from the catalog (from a browser, the client
        // that lists this server's return address); its secret, when it has
        // one, is the one Alpha Vector provisioned to this server.
        let shown = c.title.clone().unwrap_or_else(|| c.name.clone());
        // A provider that takes a client ID metadata document: the client
        // ID is this server's document, with no secret, and the provider
        // sends the browser to this server's callback, which hands the
        // answer on to `redirect_uri` (`client_metadata`).
        let cimd = if c.cimd { Some(self.cimd_client(c, &asm, &shown)?) } else { None };
        let registered: Option<(String, Option<String>)> = match (&cimd, self.sign_in_registration(c, redirect_uri)) {
            (Some((id, _)), _) => Some((id.clone(), None)),
            (None, Some(provider)) => Some(crate::registrations::client(&self.vault, provider).map_err(|e| {
                tracing::warn!("{provider}'s client: {e:#}");
                anyhow!("{} cannot be connected on this server yet: Alpha Vector has not finished setting it up here", shown)
            })?),
            (None, None) => None,
        };
        let (sent_redirect, hand_on) = match &cimd {
            Some((_, back)) => (back.as_str(), Some(redirect_uri.to_string())),
            None => (redirect_uri, None),
        };
        // A client Magnus registered itself is kept and used again for
        // every later sign-in at that server, by anyone on the server:
        // gitlab.com lets one address register about ten an hour (#208).
        let mut kept: Option<(String, String)> = None;
        let (mut client_id, mut client_secret, fresh) = match (registered, &c.client_id, s("registration_endpoint")) {
            (Some((id, secret)), _, _) => (id, secret, false),
            (None, Some(id), _) => (id.clone(), None, false),
            (None, None, Some(reg)) => {
                let name = registered_client_name(&reg, redirect_uri);
                let stored = self.vault.get(&name)?.and_then(|raw| serde_json::from_str::<Value>(raw.expose()).ok());
                let had = stored.as_ref().and_then(|v| v["client_id"].as_str().map(|id| (id.to_string(), v["client_secret"].as_str().map(String::from))));
                kept = Some((name.clone(), reg.clone()));
                match had {
                    Some((id, secret)) => (id, secret, false),
                    None => {
                        let (id, secret) = self.register_client(&name, &reg, redirect_uri).await?;
                        (id, secret, true)
                    }
                }
            }
            (None, None, None) => bail!("the app's authorization server does not let Magnus register itself, and Magnus never asks for client details"),
        };
        let verifier = random();
        let state = random();
        let scopes = suite_scopes(self, c, also, &scopes, account);
        let ask =
            Authorize { endpoint: &authorize, redirect_uri: sent_redirect, state: &state, verifier: c.pkce.then_some(verifier.as_str()), resource: &resource, scopes: &scopes };
        let address = |client_id: &str| authorize_url(&ask, client_id);
        let mut u = address(&client_id)?;
        if fresh {
            until_client_known(&egress, u.as_str()).await;
        } else if let Some((name, reg)) = &kept {
            // The provider may have dropped a client kept from before: its
            // sign-in refuses the address. Magnus registers again, once.
            if refused(&egress, u.as_str()).await {
                (client_id, client_secret) = self.register_client(name, reg, redirect_uri).await?;
                u = address(&client_id)?;
                until_client_known(&egress, u.as_str()).await;
            }
        }
        let client = Client { token_endpoint: token, revocation_endpoint: s("revocation_endpoint"), client_id, client_secret, resource, relay: None };
        let iss_required = asm["authorization_response_iss_parameter_supported"] == true;
        self.connecting.sign_ins.wait(
            state.clone(),
            Pending {
                app: c.name.clone(),
                account: account.clone(),
                verifier,
                redirect_uri: sent_redirect.into(),
                client,
                issuer,
                iss_required,
                pkce: c.pkce,
                kept: kept.map(|(name, _)| name),
                hand_on,
                store: None,
                also: also.iter().map(|a| a.name.clone()).collect(),
                signed_code: None,
                at: Instant::now(),
            },
        );
        Ok((u.to_string(), state))
    }

    /// Finish a sign-in with the code the browser brought back.
    /// Only the person who started it can finish it.
    pub async fn connector_sign_in_complete(&self, app: &str, person: &str, state: &str, code: &str, iss: Option<&str>) -> Result<()> {
        self.connector_sign_in_complete_apps(app, person, state, code, iss).await.map(|_| ())
    }

    /// Finish a sign-in and return every app (`app` and any suite companions) connected by it.
    pub async fn connector_sign_in_complete_apps(&self, app: &str, person: &str, state: &str, code: &str, iss: Option<&str>) -> Result<Vec<String>> {
        // Taken only by the person who started it: anyone else's attempt
        // leaves it waiting for them.
        let p = self.connecting.sign_ins.take(state, app, person).ok_or_else(|| anyhow!("this sign-in expired or is unknown; start again"))?;
        check_answer_issuer(iss, &p.issuer, p.iss_required)?;
        // A store's answer is finished only once its signature was checked
        // at this server's callback, where the provider sent it.
        if p.store.is_some() && p.signed_code.as_deref() != Some(code) {
            bail!("the store's answer did not come back signed by it; start again");
        }
        let c = &p.client;
        let form = if p.store.is_some() { super::store::token_form(code, c) } else { token_form(code, &p) };
        let r = crate::token_endpoint::post(&self.app_egress(), &c.token_endpoint, &form).await?;
        if !r.status().is_success() {
            let status = r.status();
            // A kept client the provider dropped: the next sign-in registers.
            if let Some(name) = &p.kept {
                if crate::egress_client::read_prefix_text(r, super::MAX_PROBE_RESPONSE_BYTES).await.contains("invalid_client") {
                    let _ = self.vault.purge(name);
                }
            }
            bail!("the app's authorization server refused the sign-in: HTTP {status}");
        }
        let v: Value = crate::egress_client::read_bounded_json(r, super::MAX_OAUTH_RESPONSE_BYTES).await?;
        let mut t = fresh_tokens(granted(&v).map_err(|e| anyhow!(e))?, p.client);
        if let Some(store) = p.store {
            let store_id = super::generation::extract_provider_identity(&json!({}), Some(&store));
            t.account = Some(store.clone());
            t.store = Some(store);
            t.subject_ref = Some(store_id.subject_ref);
            t.provider_subject = store_id.provider_subject;
            t.subject_inherited_ok = store_id.inherited_ok;
        }
        let account = p.account;
        let mut apps = vec![app.to_string()];
        apps.extend(p.also);
        for target in &apps {
            self.keep_sign_in(target, &account, t.clone()).await?;
        }
        Ok(apps)
    }

    /// Keep an account's new sign-in to an app using two-phase connection
    /// generation: prepare (`Pending`) under the checked writer, write vault
    /// outside the writer lock, then compare-and-activate (`Active`).
    pub(crate) async fn keep_sign_in(&self, app: &str, account: &super::AccountRef, mut t: Tokens) -> Result<()> {
        let shown = t.account.clone();
        let owner = account.owner.key();
        let actor = format!("person:{owner}");
        let name = account.name(app);
        let prepared = self.prepare_connection_generation(app, account, &actor).await?;
        self.brokered.stop(Some(app), crate::brokered::Whose::Account(account)).await;
        let identity = match (&t.subject_ref, t.subject_inherited_ok) {
            (Some(sref), true) => super::generation::ProviderIdentity { subject_ref: sref.clone(), provider_subject: t.provider_subject.clone(), inherited_ok: true },
            _ => super::generation::ProviderIdentity::ephemeral_unique(),
        };
        let cred_ver = super::generation::new_credential_version();
        t.connection_generation = Some(prepared.generation);
        t.credential_version = Some(cred_ver.clone());
        t.subject_ref = Some(identity.subject_ref.clone());
        t.provider_subject = identity.provider_subject.clone();
        t.subject_inherited_ok = identity.inherited_ok;
        // Vault write happens strictly outside the checked writer lock.
        // In place of any sign-in before it: a refresh of that one on its
        // way does not write it back over this (`SignInStore`).
        self.connecting.store.replace(&self.vault, &name, &serde_json::to_string(&t)?)?;
        self.live_tools.lock().await.remove(&name);
        match self.activate_connection_generation(app, account, &prepared, &identity, &cred_ver, shown, &actor).await? {
            Ok(()) => Ok(()),
            Err(conflict) => bail!("connection generation superseded before activation: {conflict:?}"),
        }
    }
}

/// The deduplicated scopes a sign-in asks for across `primary` and any companion `also` apps.
pub(crate) fn suite_scopes(k: &Kernel, primary: &Connector, also: &[Connector], listed: &[String], account: &super::AccountRef) -> Vec<String> {
    let mut all = scopes_asked(&primary.scopes, listed, &k.wanted_scopes(primary, account));
    for extra in also {
        for s in scopes_asked(&extra.scopes, &[], &k.wanted_scopes(extra, account)) {
            if !all.contains(&s) {
                all.push(s);
            }
        }
    }
    all
}

#[cfg(test)]
#[path = "sign_in_tests.rs"]
mod tests;
