//! Where a person stands with an app: their token, refreshed when it
//! expires, whether it works, what Magnus did through it, and its end.

use super::relay;
use super::sign_in::{dead_token, granted, Tokens};
use super::{AccountRef, SignInOwner, Standing, Superseded, OAUTH};
use crate::config::Connector;
use crate::events::Ev;
use crate::kernel::Kernel;
use crate::vault::Secret;
use anyhow::{Context, Result};
use serde_json::{json, Value};

/// One connected account slot on an app (`GET /v1/connectors` `accounts` list).
#[derive(Clone, Debug, serde::Serialize)]
pub struct ConnectedAccount {
    pub slot: Option<String>,
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    pub state: &'static str,
    pub connected_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Kernel {
    /// Every account `owner` (a person's id or a project's key) is signed
    /// in to `app` with, the primary first.
    pub(crate) fn accounts_of(&self, app: &str, owner: &str) -> Vec<AccountRef> {
        let owner = SignInOwner::of_key(owner);
        match self.connecting.store.sign_ins(&self.vault, Some(app), Some(&owner)) {
            Ok(all) => all.into_iter().map(|(_, a)| a).collect(),
            Err(e) => {
                tracing::warn!("{app}: sign-ins could not be listed: {e:#}");
                Vec::new()
            }
        }
    }

    /// The account `owner` acts through on `app` when no call names one:
    /// an explicitly selected default slot if active, else the primary, or
    /// else the only account there is. None when there is none, or several
    /// and no primary/selected default.
    pub(crate) fn default_account(&self, app: &str, owner: &str) -> Option<AccountRef> {
        self.read(|s| self.default_account_in(s, app, owner))
    }

    /// Same as [`Self::default_account`] when the caller already holds a
    /// `State` read guard (avoids nested `Kernel::read`).
    pub(crate) fn default_account_in(&self, s: &crate::state::State, app: &str, owner: &str) -> Option<AccountRef> {
        let all = self.accounts_of(app, owner);
        if let Some(selected) = s.connections.default_slot(owner, app) {
            if let Some(found) = all.iter().find(|a| a.slot_name() == selected) {
                return Some(found.clone());
            }
        }
        match all.as_slice() {
            [only] => Some(only.clone()),
            [first, ..] if first.slot.is_none() => Some(first.clone()),
            _ => None,
        }
    }

    /// The account `owner`'s watches read through on `c`, polled or noted
    /// from a call: for an app that takes no one's sign-in (no credential,
    /// or the organisation's key) the primary, as `resolve_account` takes
    /// it; else `default_account`, which the app's watches follow. None
    /// when the default account's sign-in has lapsed: a read through it
    /// cannot answer.
    pub(crate) fn watch_account(&self, c: &Connector, owner: &str) -> Option<AccountRef> {
        self.read(|s| self.watch_account_in(s, c, owner))
    }

    /// Same as [`Self::watch_account`] when the caller already holds a
    /// `State` read guard (avoids nested `Kernel::read`).
    pub(crate) fn watch_account_in(&self, s: &crate::state::State, c: &Connector, owner: &str) -> Option<AccountRef> {
        if c.auth.as_deref() != Some(OAUTH) {
            return Some(AccountRef::primary(owner));
        }
        self.default_account_in(s, &c.name, owner).filter(|a| !self.account_lapsed(c, a))
    }

    /// An account of `owner`'s on `c` to list its tools through: the first
    /// one the app has not refused, the primary first. The primary when
    /// there is none, so an app that takes no sign-in lists as it is.
    pub(crate) fn listing_account(&self, c: &Connector, owner: &str) -> AccountRef {
        self.accounts_of(&c.name, owner).into_iter().find(|a| !self.account_lapsed(c, a)).unwrap_or_else(|| AccountRef::primary(owner))
    }

    /// Human-readable label of the connected account (`sam@work.com`, `eu-store.myshopify.com`, or slot name).
    pub(crate) fn slot_account_label(&self, app: &str, account: &AccountRef) -> Option<String> {
        let stored = self.stored_sign_in(app, account);
        let slot_tag = account.slot.as_ref().map(|s| s.as_str().to_string());
        match (stored.and_then(|t| t.account.or(t.store)), slot_tag) {
            (Some(acc), Some(sl)) if !acc.eq_ignore_ascii_case(&sl) && !acc.starts_with(&format!("{sl}.")) => Some(format!("{acc} ({sl})")),
            (Some(acc), _) => Some(acc),
            (None, Some(sl)) => Some(sl),
            (None, None) => None,
        }
    }

    /// Resolve connected people on `app` whose OAuth account email (or primary account email)
    /// matches `email`, used exclusively to route authenticated Pub/Sub push hints.
    pub(crate) fn connected_owners_for_email(&self, app: &str, email: &str) -> Vec<String> {
        let norm = email.trim();
        if norm.is_empty() {
            return Vec::new();
        }
        let Some(c) = self.connector(app) else {
            return Vec::new();
        };
        let mut owners = Vec::new();
        for person_id in self.people().ids() {
            if !self.connected(&c, &person_id) || self.lapsed(&c, &person_id) {
                continue;
            }
            let matches_oauth = self
                .accounts_of(app, &person_id)
                .into_iter()
                .any(|acc| self.stored_sign_in(app, &acc).and_then(|t| t.account).is_some_and(|a| a.trim().eq_ignore_ascii_case(norm)));
            if matches_oauth {
                owners.push(person_id);
            }
        }
        if owners.is_empty() {
            if let Some(pid) = crate::channels::driver::by_email(self, norm) {
                if self.connected(&c, &pid) && !self.lapsed(&c, &pid) {
                    owners.push(pid);
                }
            }
        }
        owners
    }

    /// The bearer token for an app, through exactly this account: none
    /// when it is not signed in, never another account's.
    pub(crate) async fn connector_secret(&self, c: &Connector, account: &AccountRef) -> Result<Option<Secret>> {
        let Some(org) = &c.credential else { return Ok(None) };
        if c.auth.as_deref() != Some(OAUTH) {
            return self.vault.get(org);
        }
        let name = &account.name(&c.name);
        let store = &self.connecting.store;
        let _turn = store.refreshing(name).await;
        let (generation, raw) = store.read(&self.vault, name)?;
        let Some(raw) = raw else { return Ok(None) };
        let mut t: Tokens = serde_json::from_str(raw.expose()).context("stored sign-in")?;
        if t.lapsed {
            return Ok(None);
        }
        let now = chrono::Utc::now().timestamp();
        if !t.expires_at.is_some_and(|at| at - REFRESH_EARLY_SECONDS <= now) {
            return Ok(Some(Secret::new(t.access_token)));
        }
        let Some(refresh) = t.refresh_token.clone() else { return Ok(None) };
        let v = match refresh_at_app(self, c, &t, refresh).await {
            Answer::Tokens(v) if !dead_token(&v) => v,
            Answer::Unreachable => return Ok(None),
            Answer::Tokens(_) | Answer::Refused => {
                let _ = store.write_back(&self.vault, name, generation, lapse)?;
                return Ok(None);
            }
        };
        let Ok(g) = granted(&v) else { return Ok(None) };
        // Reject silent principal substitution on refresh: a changed subject requires fresh scope approval.
        if g.identity.inherited_ok && t.subject_inherited_ok && t.subject_ref.as_deref() != Some(g.identity.subject_ref.as_str()) {
            let _ = store.write_back(&self.vault, name, generation, lapse)?;
            return Ok(None);
        }
        let rotated_cred = super::generation::new_credential_version();
        let conn_gen = t.connection_generation;
        t.access_token = g.access;
        if let Some(r) = g.refresh {
            t.refresh_token = Some(r);
        }
        if g.account.is_some() {
            t.account = g.account;
        }
        t.lifetime = g.expires.or(t.lifetime).or(Some(DEFAULT_LIFETIME_SECONDS));
        t.expires_at = t.lifetime.map(|s| now.saturating_add(s));
        t.credential_version = Some(rotated_cred.clone());
        let made = serde_json::to_string(&t)?;
        let onto = |stored: &str| -> Result<String> {
            let mut kept: Tokens = serde_json::from_str(stored).context("stored sign-in")?;
            (kept.access_token, kept.refresh_token, kept.account, kept.lifetime, kept.expires_at, kept.credential_version) =
                (t.access_token.clone(), t.refresh_token.clone(), t.account.clone(), t.lifetime, t.expires_at, t.credential_version.clone());
            Ok(serde_json::to_string(&kept)?)
        };
        match store.write_back(&self.vault, name, generation, onto)? {
            Ok(()) => {
                if let Some(cg) = conn_gen {
                    let _ = self.rotate_credential_version(&c.name, account, cg, &rotated_cred, Some(&g.identity), "kernel").await;
                }
                Ok(Some(Secret::new(t.access_token)))
            }
            Err(Superseded::Replaced) => {
                Ok(store.get(&self.vault, name)?.and_then(|raw| serde_json::from_str::<Tokens>(raw.expose()).ok()).filter(|t| !t.lapsed).map(|t| Secret::new(t.access_token)))
            }
            Err(Superseded::Ended) => {
                let (done, detail) = revoke(self, &made).await;
                tracing::info!("{}: a refresh finished after the sign-in ended; its tokens revoked {done}: {detail}", c.name);
                Ok(None)
            }
        }
    }

    /// Where `person` stands with an app: connected while any of their
    /// accounts on it works. When they signed in and as whom, of the
    /// account they act through (`default_account`), or else their first.
    pub async fn standing(&self, c: &Connector, person: &str) -> (Standing, Option<i64>, Option<String>) {
        if c.credential.is_none() || c.auth.as_deref() != Some(OAUTH) {
            let connected = self.connected(c, person) && !crate::consent::awaits_connect(self, c);
            return (if connected { Standing::Connected } else { Standing::Available }, None, None);
        }
        let all = self.accounts_of(&c.name, person);
        let Some(shown) = self.default_account(&c.name, person).or_else(|| all.first().cloned()) else { return (Standing::Available, None, None) };
        let (at, account) = self.stored_sign_in(&c.name, &shown).map(|t| (t.connected_at, t.account)).unwrap_or_default();
        let mut works = false;
        for a in &all {
            if self.connector_secret(c, a).await.ok().flatten().is_some() {
                works = true;
                break;
            }
        }
        (if works { Standing::Connected } else { Standing::NeedsAttention }, at, account)
    }

    /// Every connected account of `owner` on `c`, primary first.
    pub async fn connected_accounts(&self, c: &Connector, owner: &str) -> Vec<ConnectedAccount> {
        if c.credential.is_none() || c.auth.as_deref() != Some(OAUTH) {
            return Vec::new();
        }
        let accounts = self.accounts_of(&c.name, owner);
        let mut out = Vec::with_capacity(accounts.len());
        for a in accounts {
            let Some(t) = self.stored_sign_in(&c.name, &a) else { continue };
            let works = self.connector_secret(c, &a).await.ok().flatten().is_some();
            out.push(ConnectedAccount {
                slot: a.slot.map(|s| s.as_str().to_string()),
                account: t.account,
                store: t.store,
                state: if works { Standing::Connected.as_str() } else { Standing::NeedsAttention.as_str() },
                connected_at: t.connected_at.and_then(|s| chrono::DateTime::from_timestamp(s, 0)),
            });
        }
        out
    }

    /// What Magnus did through an app for a person, newest first.
    pub fn recent_uses(&self, app: &str, person: &str, n: usize) -> Vec<Value> {
        let prefix = format!("{app}__");
        let mut uses: Vec<(chrono::DateTime<chrono::Utc>, Value)> = self.read(|s| {
            s.runs
                .values()
                .filter(|r| r.person == person)
                .flat_map(|r| r.intents.values().filter(|i| i.tool.starts_with(&prefix)).map(move |i| (r, i)))
                .map(|(r, i)| {
                    let done = i.result.as_ref().map(|x| !x.is_error);
                    (i.at, json!({ "action": i.tool[prefix.len()..].replace(['_', '-'], " "), "task": r.task, "at": i.at, "worked": done }))
                })
                .collect()
        });
        uses.sort_by_key(|a| std::cmp::Reverse(a.0));
        uses.into_iter().take(n).map(|(_, v)| v).collect()
    }

    /// The app asked for access this account's sign-in does not hold.
    pub(crate) fn want_scopes(&self, app: &str, account: &AccountRef, scopes: &[String]) -> Result<()> {
        self.connecting.store.amend(&self.vault, &account.name(app), |now| {
            let mut t: Tokens = serde_json::from_str(now).context("stored sign-in")?;
            for s in scopes {
                if !t.wants.contains(s) {
                    t.wants.push(s.clone());
                }
            }
            Ok(serde_json::to_string(&t)?)
        })
    }

    /// This account's sign-in to an app as stored, when there is one.
    fn stored_sign_in(&self, app: &str, account: &AccountRef) -> Option<Tokens> {
        self.connecting.store.get(&self.vault, &account.name(app)).ok().flatten().and_then(|raw| serde_json::from_str::<Tokens>(raw.expose()).ok())
    }

    /// The access the app asked of this account's sign-in that it does not hold.
    pub(crate) fn wanted_scopes(&self, c: &Connector, account: &AccountRef) -> Vec<String> {
        self.stored_sign_in(&c.name, account).map(|t| t.wants).unwrap_or_default()
    }

    /// Whether the app asked any of `owner`'s accounts on it for more access.
    pub(crate) fn wants_more_access(&self, c: &Connector, owner: &str) -> bool {
        self.accounts_of(&c.name, owner).iter().any(|a| !self.wanted_scopes(c, a).is_empty())
    }

    /// Whether the app refused this account's sign-in.
    pub(crate) fn account_lapsed(&self, c: &Connector, account: &AccountRef) -> bool {
        c.auth.as_deref() == Some(OAUTH) && self.stored_sign_in(&c.name, account).is_some_and(|t| t.lapsed)
    }

    /// Whether the app refused every one of `owner`'s sign-ins to it, so
    /// none of their accounts on it works.
    pub fn lapsed(&self, c: &Connector, owner: &str) -> bool {
        let all = self.accounts_of(&c.name, owner);
        c.auth.as_deref() == Some(OAUTH) && !all.is_empty() && all.iter().all(|a| self.account_lapsed(c, a))
    }

    /// Whether `owner` (a person's id or a project's key) can use an app
    /// now: it takes no sign-in, its key is set, or they signed in to it
    /// with any account.
    pub fn connected(&self, c: &Connector, owner: &str) -> bool {
        match (&c.credential, c.auth.as_deref()) {
            (Some(_), Some(OAUTH)) => !self.accounts_of(&c.name, owner).is_empty(),
            _ => self.signed_in(c, &AccountRef::primary(owner)),
        }
    }

    /// Whether this account can use an app now: it takes no sign-in, its
    /// key is set, or this account is signed in to it.
    pub(crate) fn signed_in(&self, c: &Connector, account: &AccountRef) -> bool {
        match (&c.credential, c.auth.as_deref()) {
            (None, _) => true,
            (Some(_), Some(OAUTH)) => self.connecting.store.get(&self.vault, &account.name(&c.name)).is_ok_and(|s| s.is_some()),
            (Some(org), _) => self.vault.names().is_ok_and(|n| n.contains(org)),
        }
    }

    /// End one account's sign-in to an app: a person's, a project's, or
    /// one named slot of theirs. Every other account stays as it is.
    /// Commits a `Disconnected` tombstone before credential cleanup so active
    /// verification and dispatch eligibility end immediately.
    pub(crate) async fn disconnect(&self, app: &str, account: &AccountRef, actor: &str) -> Result<Option<(bool, String)>> {
        let name = account.name(app);
        let store = &self.connecting.store;
        if store.get(&self.vault, &name)?.is_none() {
            return Ok(None);
        }
        let owner = account.owner.key();
        // Commit tombstone before any credential cleanup or revocation.
        self.commit_disconnect_tombstone(app, account, actor).await?;
        // The app's push subscriptions are made through the account it acts
        // through by default (`push_subs`): only that one's end ends them.
        if self.default_account(app, &owner).as_ref() == Some(account) {
            self.unsubscribe_push(app, account).await;
        }
        if let Some(c) = self.connector(app).filter(|c| c.store_domain.is_some()) {
            let _ = self.connector_secret(&c, account).await;
        }
        let Some((generation, s)) = store.ending(&self.vault, &name)? else { return Ok(None) };
        let (done, detail) = if self.shares_grant(app, account, s.expose()) {
            (false, format!("{KEPT_FOR_SUITE}: another connected app still uses this sign-in"))
        } else {
            revoke_app(self, Some(app), s.expose()).await
        };
        store.ended(&self.vault, &name, generation)?;
        self.live_tools.lock().await.remove(&name);
        self.brokered.stop(Some(app), crate::brokered::Whose::Account(account)).await;
        let key = account.key();
        tracing::info!("{key} disconnected {app}: revoked {done}: {detail}");
        self.emit(actor, Ev::AppDisconnected { app: app.to_string(), person: owner, at_provider: done, detail: detail.clone() }).await?;
        Ok(Some((done, detail)))
    }

    /// End one account's sign-in locally (without outbound refresh or uninstall calls),
    /// used when the store itself told Magnus it removed the app (`shop/redact`).
    pub(crate) async fn disconnect_local(&self, app: &str, account: &AccountRef, actor: &str, detail: &str) -> Result<bool> {
        let name = account.name(app);
        let store = &self.connecting.store;
        if store.get(&self.vault, &name)?.is_none() {
            return Ok(false);
        }
        let owner = account.owner.key();
        self.commit_disconnect_tombstone(app, account, actor).await?;
        if self.default_account(app, &owner).as_ref() == Some(account) {
            self.unsubscribe_push(app, account).await;
        }
        let Some((generation, _)) = store.ending(&self.vault, &name)? else { return Ok(false) };
        store.ended(&self.vault, &name, generation)?;
        self.live_tools.lock().await.remove(&name);
        self.brokered.stop(Some(app), crate::brokered::Whose::Account(account)).await;
        tracing::info!("{} disconnected {app} locally ({detail})", account.key());
        self.emit(actor, Ev::AppDisconnected { app: app.to_string(), person: owner, at_provider: true, detail: detail.to_string() }).await?;
        Ok(true)
    }

    /// Whether another connected app or account of the same owner holds the same OAuth grant.
    pub(crate) fn shares_grant(&self, app: &str, account: &AccountRef, raw: &str) -> bool {
        let Ok(ending) = serde_json::from_str::<Tokens>(raw) else { return false };
        let Ok(others) = self.connecting.store.sign_ins(&self.vault, None, Some(&account.owner)) else { return false };
        for (other_app, other) in others {
            if other_app == app && &other == account {
                continue;
            }
            let Ok(Some(other_raw)) = self.connecting.store.get(&self.vault, &other.name(&other_app)) else { continue };
            let Ok(other) = serde_json::from_str::<Tokens>(other_raw.expose()) else { continue };
            let same_refresh = ending.refresh_token.is_some() && ending.refresh_token == other.refresh_token;
            let same_access = ending.refresh_token.is_none() && !ending.access_token.is_empty() && ending.access_token == other.access_token;
            if same_refresh || same_access {
                return true;
            }
        }
        false
    }

    /// End every sign-in `owner` holds across all apps and account slots.
    pub(crate) async fn end_sign_ins_of(&self, owner: &SignInOwner, actor: &str) -> Result<usize> {
        let mut n = 0;
        for (app, account) in self.connecting.store.sign_ins(&self.vault, None, Some(owner))? {
            if self.disconnect(&app, &account, actor).await?.is_some() {
                n += 1;
            }
        }
        Ok(n)
    }
}

/// Prefix on `disconnect`'s detail when a sibling app from a suite sign-in still uses the grant.
pub(crate) const KEPT_FOR_SUITE: &str = "kept at the provider for another connected app";

/// How early a token is refreshed, so it does not expire on its way.
const REFRESH_EARLY_SECONDS: i64 = 60;
/// A refreshed token's lifetime in seconds, when the app never said one.
const DEFAULT_LIFETIME_SECONDS: i64 = 3600;

/// What the app said to a refresh.
enum Answer {
    Tokens(Value),
    /// It refused: the sign-in no longer works.
    Refused,
    /// It could not be reached: the sign-in stands until it expires.
    Unreachable,
}

/// Ask for a fresh token: through the relay, which holds the client's
/// secret, or at the app's own token endpoint.
async fn refresh_at_app(k: &Kernel, c: &Connector, t: &Tokens, refresh: String) -> Answer {
    if let Some(provider) = &t.client.relay {
        return match relay::refresh(k, provider, &refresh).await {
            Ok(relay::Refreshed::Tokens { tokens }) => Answer::Tokens(tokens.as_answer()),
            Ok(relay::Refreshed::Refused { reason }) => {
                tracing::warn!("refresh for {} through the relay refused: {reason}", c.name);
                Answer::Refused
            }
            Err(e) => {
                tracing::warn!("refresh for {} through the relay: {e:#}", c.name);
                Answer::Unreachable
            }
        };
    }
    let mut form =
        vec![("grant_type", "refresh_token".to_string()), ("refresh_token", refresh), ("client_id", t.client.client_id.clone()), ("resource", t.client.resource.clone())];
    form.retain(|(k, v)| *k != "resource" || !v.is_empty());
    if let Some(s) = &t.client.client_secret {
        form.push(("client_secret", s.clone()));
    }
    match crate::token_endpoint::post(&k.app_egress(), &t.client.token_endpoint, &form).await {
        Ok(r) if r.status().is_success() => Answer::Tokens(crate::egress_client::read_bounded_json(r, super::MAX_OAUTH_RESPONSE_BYTES).await.unwrap_or_default()),
        Ok(r) => {
            tracing::warn!("refresh for {}: HTTP {}", c.name, r.status());
            if r.status().is_client_error() {
                Answer::Refused
            } else {
                Answer::Unreachable
            }
        }
        Err(e) => {
            tracing::warn!("refresh for {}: {e}", c.name);
            Answer::Unreachable
        }
    }
}

/// A stored sign-in marked as refused by the app.
fn lapse(stored: &str) -> Result<String> {
    let mut t: Tokens = serde_json::from_str(stored).context("stored sign-in")?;
    t.lapsed = true;
    Ok(serde_json::to_string(&t)?)
}

/// Revoke a signed-in app's tokens at its authorization server (RFC 7009):
/// whether it was done there, and what happened.
pub async fn revoke(k: &Kernel, stored: &str) -> (bool, String) {
    revoke_app(k, None, stored).await
}

pub(crate) async fn revoke_app(k: &Kernel, app: Option<&str>, stored: &str) -> (bool, String) {
    let Ok(t) = serde_json::from_str::<Tokens>(stored) else { return (false, "the stored sign-in could not be read".into()) };
    if let Some(provider) = &t.client.relay {
        return relay::revoke(k, provider, &[(t.refresh_token.clone(), "refresh_token"), (Some(t.access_token.clone()), "access_token")]).await;
    }
    // A store's sign-in ends at the store: the app is removed from it.
    if let Some(store) = &t.store {
        return super::store::uninstall(k, app, &t, store).await;
    }
    let Some(endpoint) = t.client.revocation_endpoint.clone() else {
        return (false, "the app publishes no revocation endpoint; its tokens stay valid until they expire".into());
    };
    let mut done = vec![];
    for (token, hint) in [(t.refresh_token.clone(), "refresh_token"), (Some(t.access_token.clone()), "access_token")] {
        let Some(token) = token else { continue };
        let mut form = vec![("token", token), ("token_type_hint", hint.to_string()), ("client_id", t.client.client_id.clone())];
        if let Some(s) = &t.client.client_secret {
            form.push(("client_secret", s.clone()));
        }
        match k.app_egress().send(reqwest::Method::POST, &endpoint, |r| r.form(&form)).await {
            Ok(r) if r.status().is_success() => done.push(hint),
            Ok(r) => return (false, format!("the app refused to revoke its {hint}: HTTP {}", r.status())),
            Err(e) => return (false, format!("could not reach the app's revocation endpoint: {e}")),
        }
    }
    (true, format!("revoked by the app ({})", done.join(", ")))
}

#[cfg(test)]
#[path = "standing_tests.rs"]
mod tests;
