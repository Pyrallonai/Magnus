//! Connection generation lifecycle (`ConnectionChangedV1`, Revision 2 §2.0):
//!
//! - Two-phase sign-in: allocate a `Pending` generation under `try_emit_all`
//!   (invalidating former generations immediately), perform vault I/O outside
//!   the writer lock, then compare-and-activate the exact pending generation.
//! - Disconnect commits a `Disconnected` tombstone under `try_emit_all` BEFORE
//!   credential cleanup or provider revocation.
//! - Verified token refresh rotates `credential_version` without resetting
//!   `generation` or history, while rejecting a changed provider subject.
//! - Default-account switch bumps `selector_revision` for `(owner, connector)`
//!   without disturbing explicit unrelated slots.
//! - Crash reconciliation inspects unfinished `Pending` entries against the
//!   vault outside the writer lock, holding verification while identity is
//!   uncertain.

use super::sign_in::Tokens;
use super::AccountRef;
use crate::commit::WriteOutcome;
use crate::events::{ConnectionChangedPayload, ConnectionLifecycle, Ev};
use crate::kernel::{CheckedPlan, Kernel};
use anyhow::{anyhow, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Provider principal identity extracted from a token exchange or store sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderIdentity {
    /// Non-PII opaque reference (`subj_<hex>` when stable, `conn_<uuid>` when not).
    pub subject_ref: String,
    /// Raw provider subject + tenant string stored in owner-scoped erasable `public.content`.
    pub provider_subject: Option<String>,
    /// True only when the provider supplied a stable immutable subject (including tenant).
    /// When false, each authorization gets a unique connection ID and cannot inherit coverage.
    pub inherited_ok: bool,
}

impl ProviderIdentity {
    /// Deterministic opaque reference for a known immutable provider subject.
    pub fn from_stable_subject(raw_subject: String) -> Self {
        let digest = hex::encode(Sha256::digest(raw_subject.as_bytes()));
        Self { subject_ref: format!("subj_{}", &digest[..32]), provider_subject: Some(raw_subject), inherited_ok: true }
    }

    /// Unique non-inheritable connection identity when the provider supplies no stable subject.
    pub fn ephemeral_unique() -> Self {
        Self { subject_ref: format!("conn_{}", uuid::Uuid::new_v4().simple()), provider_subject: None, inherited_ok: false }
    }
}

/// Extract an immutable provider subject (including tenant where applicable) from
/// an OAuth token response or per-store host.
pub fn extract_provider_identity(answer: &Value, store: Option<&str>) -> ProviderIdentity {
    use base64::Engine;
    if let Some(s) = store.filter(|s| !s.is_empty()) {
        return ProviderIdentity::from_stable_subject(format!("shopify|{}", s.to_ascii_lowercase()));
    }
    if let Some(claims) = answer["id_token"].as_str().and_then(|t| t.split('.').nth(1)) {
        if let Ok(raw) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(claims.trim_end_matches('=')) {
            if let Ok(c) = serde_json::from_slice::<Value>(&raw) {
                if let Some(sub) = c["sub"].as_str().filter(|s| !s.is_empty()) {
                    let iss = c["iss"].as_str().unwrap_or_default().trim_end_matches('/');
                    let tenant = c["tid"].as_str().or_else(|| c["hd"].as_str()).unwrap_or_default();
                    return ProviderIdentity::from_stable_subject(format!("oidc|{iss}|{tenant}|{sub}"));
                }
            }
        }
    }
    if let (Some(user), Some(ws_id), _) = super::sign_in::slack_ids(answer) {
        return ProviderIdentity::from_stable_subject(format!("slack|{ws_id}|{user}"));
    }
    ProviderIdentity::ephemeral_unique()
}

/// Allocate a fresh nonsecret credential version reference.
pub fn new_credential_version() -> String {
    format!("cred_{}", uuid::Uuid::new_v4().simple())
}

/// Result of phase 1 (`prepare_connection_generation`), carried across vault I/O
/// to phase 2 (`activate_connection_generation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedGeneration {
    pub generation: u64,
    pub grant_revision: u64,
    pub selector_revision: u64,
    pub default_slot: Option<String>,
}

/// Typed conflict returned when a connection generation was superseded, revoked,
/// or changed identity before activation or credential rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenerationConflict {
    /// Another sign-in or disconnect advanced the slot past the expected generation.
    Superseded { expected: u64, current: Option<u64> },
    /// Slot is no longer in the expected lifecycle state (e.g. disconnected).
    InvalidState { expected: ConnectionLifecycle, current: Option<ConnectionLifecycle> },
    /// A token refresh returned a different provider subject than the active generation.
    SubjectChanged,
}

/// Outcome of reconciling a `Pending` slot against the vault after a crash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Slot was not pending (already active, disconnected, or absent).
    NotPending,
    /// Pending entry could not be verified against the vault; remains held (`Pending`).
    HeldUncertain(&'static str),
    /// Vault matched the exact pending generation and stable identity; activated.
    Activated { generation: u64 },
}

impl Kernel {
    /// Phase 1 of sign-in / replacement: reserve the next monotonic generation as
    /// `Pending` under the checked writer (no vault I/O under the lock). Former
    /// claims, proofs and dispatch eligibility for prior generations end immediately.
    pub(crate) async fn prepare_connection_generation(&self, app: &str, account: &AccountRef, actor: &str) -> Result<PreparedGeneration> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        let app_s = app.to_string();
        let actor_s = actor.to_string();
        let out = self
            .try_emit_all::<PreparedGeneration, ()>(move |state| {
                let next_gen = state.connections.next_generation(&owner, &app_s, &slot);
                let next_grant = state.connections.grant_revision(&owner, &app_s, &slot).saturating_add(1);
                let cur_sel = state.connections.selector_revision(&owner, &app_s);
                let cur_default = state.connections.default_slot(&owner, &app_s).map(String::from);
                // If this slot was previously the default or is taking over primary, bump selector_revision
                // so selector-dependent bindings invalidate immediately while unrelated explicit slots stay independent.
                let affects_default = cur_default.as_deref() == Some(slot.as_str()) || (cur_default.is_none() && slot == crate::state::connections::PRIMARY_SLOT);
                let next_sel = if affects_default { cur_sel.saturating_add(1) } else { cur_sel };
                let prep = PreparedGeneration { generation: next_gen, grant_revision: next_grant, selector_revision: next_sel, default_slot: cur_default };
                let ev = Ev::ConnectionChanged(ConnectionChangedPayload {
                    v: 1,
                    owner: owner.clone(),
                    connector: app_s.clone(),
                    slot: slot.clone(),
                    generation: next_gen,
                    lifecycle: ConnectionLifecycle::Pending,
                    subject_ref: None,
                    credential_version: None,
                    grant_revision: next_grant,
                    selector_revision: next_sel,
                    subject_inherited_ok: false,
                    default_slot: None,
                    provider_subject: None,
                    account_label: None,
                });
                CheckedPlan::Emit(vec![(actor_s.clone(), ev)], prep)
            })
            .await?;
        match out {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(receipt),
            WriteOutcome::Conflict(()) => Err(anyhow!("unexpected conflict preparing connection generation")),
        }
    }

    /// Phase 2 of sign-in / replacement: compare-and-activate `prepared.generation`
    /// after the vault write completes outside the writer lock. An obsolete callback
    /// or superseded sign-in cannot reactivate an older generation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn activate_connection_generation(
        &self,
        app: &str,
        account: &AccountRef,
        prepared: &PreparedGeneration,
        identity: &ProviderIdentity,
        credential_version: &str,
        shown: Option<String>,
        actor: &str,
    ) -> Result<std::result::Result<(), GenerationConflict>> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        let app_s = app.to_string();
        let actor_s = actor.to_string();
        let expected_gen = prepared.generation;
        let grant_rev = prepared.grant_revision;
        let id_clone = identity.clone();
        let cred_ver = credential_version.to_string();
        let out = self
            .try_emit_all::<(), GenerationConflict>(move |state| {
                match state.connections.get(&owner, &app_s, &slot) {
                    Some(cur) if cur.generation != expected_gen => {
                        return CheckedPlan::Conflict(GenerationConflict::Superseded { expected: expected_gen, current: Some(cur.generation) });
                    }
                    Some(cur) if cur.lifecycle != ConnectionLifecycle::Pending => {
                        return CheckedPlan::Conflict(GenerationConflict::InvalidState { expected: ConnectionLifecycle::Pending, current: Some(cur.lifecycle) });
                    }
                    None => {
                        return CheckedPlan::Conflict(GenerationConflict::Superseded { expected: expected_gen, current: None });
                    }
                    _ => {}
                }
                let cur_sel = state.connections.selector_revision(&owner, &app_s);
                let cur_default = state.connections.default_slot(&owner, &app_s).map(String::from);
                // Determine whether activating this slot changes the effective default.
                let mut active = state.connections.active_slots(&owner, &app_s);
                if !active.contains(&slot) {
                    active.push(slot.clone());
                    active.sort_by(|a, b| (a != crate::state::connections::PRIMARY_SLOT, a.as_str()).cmp(&(b != crate::state::connections::PRIMARY_SLOT, b.as_str())));
                }
                let next_default = if let Some(ref cur_d) = cur_default {
                    if active.contains(cur_d) {
                        Some(cur_d.clone())
                    } else {
                        active.first().cloned()
                    }
                } else {
                    match active.as_slice() {
                        [only] => Some(only.clone()),
                        [first, ..] if first == crate::state::connections::PRIMARY_SLOT => Some(first.clone()),
                        _ => None,
                    }
                };
                let next_sel = if next_default != cur_default { cur_sel.saturating_add(1) } else { cur_sel };
                let changed = Ev::ConnectionChanged(ConnectionChangedPayload {
                    v: 1,
                    owner: owner.clone(),
                    connector: app_s.clone(),
                    slot: slot.clone(),
                    generation: expected_gen,
                    lifecycle: ConnectionLifecycle::Active,
                    subject_ref: Some(id_clone.subject_ref.clone()),
                    credential_version: Some(cred_ver.clone()),
                    grant_revision: grant_rev,
                    selector_revision: next_sel,
                    subject_inherited_ok: id_clone.inherited_ok,
                    default_slot: next_default,
                    provider_subject: id_clone.provider_subject.clone(),
                    account_label: shown.clone(),
                });
                let connected = Ev::AppConnected { app: app_s.clone(), person: owner.clone(), account: shown.clone() };
                CheckedPlan::Emit(vec![(actor_s.clone(), changed), (actor_s.clone(), connected)], ())
            })
            .await?;
        match out {
            WriteOutcome::Committed { .. } | WriteOutcome::Replayed(()) => Ok(Ok(())),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Rotate `credential_version` after a verified token refresh for the same
    /// principal, slot, and scope without resetting `generation` or history.
    pub(crate) async fn rotate_credential_version(
        &self,
        app: &str,
        account: &AccountRef,
        expected_generation: u64,
        new_credential_version: &str,
        refreshed_identity: Option<&ProviderIdentity>,
        actor: &str,
    ) -> Result<std::result::Result<(), GenerationConflict>> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        let app_s = app.to_string();
        let actor_s = actor.to_string();
        let cred_ver = new_credential_version.to_string();
        let refreshed = refreshed_identity.cloned();
        let out = self
            .try_emit_all::<(), GenerationConflict>(move |state| {
                let Some(cur) = state.connections.get(&owner, &app_s, &slot) else {
                    return CheckedPlan::Conflict(GenerationConflict::Superseded { expected: expected_generation, current: None });
                };
                if cur.generation != expected_generation {
                    return CheckedPlan::Conflict(GenerationConflict::Superseded { expected: expected_generation, current: Some(cur.generation) });
                }
                if cur.lifecycle != ConnectionLifecycle::Active {
                    return CheckedPlan::Conflict(GenerationConflict::InvalidState { expected: ConnectionLifecycle::Active, current: Some(cur.lifecycle) });
                }
                if let Some(ref r) = refreshed {
                    if r.inherited_ok && cur.subject_ref.as_deref() != Some(r.subject_ref.as_str()) {
                        return CheckedPlan::Conflict(GenerationConflict::SubjectChanged);
                    }
                }
                let ev = Ev::ConnectionChanged(ConnectionChangedPayload {
                    v: 1,
                    owner: owner.clone(),
                    connector: app_s.clone(),
                    slot: slot.clone(),
                    generation: cur.generation,
                    lifecycle: ConnectionLifecycle::Active,
                    subject_ref: cur.subject_ref.clone(),
                    credential_version: Some(cred_ver.clone()),
                    grant_revision: cur.grant_revision,
                    selector_revision: cur.selector_revision,
                    subject_inherited_ok: cur.subject_inherited_ok,
                    default_slot: state.connections.default_slot(&owner, &app_s).map(String::from),
                    provider_subject: refreshed.as_ref().and_then(|r| r.provider_subject.clone()),
                    account_label: None,
                });
                CheckedPlan::Emit(vec![(actor_s.clone(), ev)], ())
            })
            .await?;
        match out {
            WriteOutcome::Committed { .. } | WriteOutcome::Replayed(()) => Ok(Ok(())),
            WriteOutcome::Conflict(c) => Ok(Err(c)),
        }
    }

    /// Commit a `Disconnected` tombstone under the checked writer BEFORE any
    /// provider revocation or vault cleanup. Immediately invalidates active
    /// claims, proofs, and dispatch eligibility on prior generations.
    pub(crate) async fn commit_disconnect_tombstone(&self, app: &str, account: &AccountRef, actor: &str) -> Result<u64> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        let app_s = app.to_string();
        let actor_s = actor.to_string();
        let out = self
            .try_emit_all::<u64, ()>(move |state| {
                let next_gen = state.connections.next_generation(&owner, &app_s, &slot);
                let grant_rev = state.connections.grant_revision(&owner, &app_s, &slot);
                let cur_sel = state.connections.selector_revision(&owner, &app_s);
                let cur_default = state.connections.default_slot(&owner, &app_s).map(String::from);
                let was_default = cur_default.as_deref() == Some(slot.as_str());
                let next_sel = if was_default { cur_sel.saturating_add(1) } else { cur_sel };
                let ev = Ev::ConnectionChanged(ConnectionChangedPayload {
                    v: 1,
                    owner: owner.clone(),
                    connector: app_s.clone(),
                    slot: slot.clone(),
                    generation: next_gen,
                    lifecycle: ConnectionLifecycle::Disconnected,
                    subject_ref: None,
                    credential_version: None,
                    grant_revision: grant_rev,
                    selector_revision: next_sel,
                    subject_inherited_ok: false,
                    default_slot: None,
                    provider_subject: None,
                    account_label: None,
                });
                CheckedPlan::Emit(vec![(actor_s.clone(), ev)], next_gen)
            })
            .await?;
        match out {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(receipt),
            WriteOutcome::Conflict(()) => Err(anyhow!("unexpected conflict committing disconnect tombstone")),
        }
    }

    /// Explicitly switch the default account slot for `(owner, app)`. Bumps
    /// `selector_revision` so selector-dependent bindings invalidate immediately,
    /// while explicit unrelated slots retain their own generation untouched.
    pub async fn switch_default_account(&self, app: &str, owner: &str, target_slot: &str, actor: &str) -> Result<u64> {
        let owner_s = owner.to_string();
        let app_s = app.to_string();
        let slot_s = target_slot.to_string();
        let actor_s = actor.to_string();
        let out = self
            .try_emit_all::<u64, String>(move |state| {
                let Some(cur) = state.connections.get(&owner_s, &app_s, &slot_s) else {
                    return CheckedPlan::Conflict(format!("slot {slot_s:?} is not connected for {app_s}"));
                };
                if cur.lifecycle != ConnectionLifecycle::Active {
                    return CheckedPlan::Conflict(format!("slot {slot_s:?} is not active for {app_s}"));
                }
                let cur_sel = state.connections.selector_revision(&owner_s, &app_s);
                if state.connections.default_slot(&owner_s, &app_s) == Some(slot_s.as_str()) {
                    return CheckedPlan::Replay(cur_sel);
                }
                let next_sel = cur_sel.saturating_add(1);
                let ev = Ev::ConnectionChanged(ConnectionChangedPayload {
                    v: 1,
                    owner: owner_s.clone(),
                    connector: app_s.clone(),
                    slot: slot_s.clone(),
                    generation: cur.generation,
                    lifecycle: ConnectionLifecycle::Active,
                    subject_ref: cur.subject_ref.clone(),
                    credential_version: cur.credential_version.clone(),
                    grant_revision: cur.grant_revision,
                    selector_revision: next_sel,
                    subject_inherited_ok: cur.subject_inherited_ok,
                    default_slot: Some(slot_s.clone()),
                    provider_subject: None,
                    account_label: None,
                });
                CheckedPlan::Emit(vec![(actor_s.clone(), ev)], next_sel)
            })
            .await?;
        match out {
            WriteOutcome::Committed { receipt, .. } | WriteOutcome::Replayed(receipt) => Ok(receipt),
            WriteOutcome::Conflict(msg) => Err(anyhow!(msg)),
        }
    }

    /// Reconcile a `Pending` slot after an interruption between prepare and activate.
    /// Reads the vault OUTSIDE the writer lock; holds (`Pending`) whenever vault
    /// state is missing, mismatched, or lacks confirmed identity.
    pub async fn reconcile_pending_connection(&self, app: &str, account: &AccountRef) -> Result<ReconcileOutcome> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        let pending = self.read(|s| s.connections.get(&owner, app, &slot).cloned());
        let Some(rec) = pending.filter(|r| r.lifecycle == ConnectionLifecycle::Pending) else {
            return Ok(ReconcileOutcome::NotPending);
        };
        // Vault read happens strictly outside the writer lock.
        let stored = self.connecting.store.get(&self.vault, &account.name(app))?.and_then(|raw| serde_json::from_str::<Tokens>(raw.expose()).ok());
        let Some(tokens) = stored else {
            return Ok(ReconcileOutcome::HeldUncertain("vault entry missing for pending generation"));
        };
        if tokens.connection_generation != Some(rec.generation) {
            return Ok(ReconcileOutcome::HeldUncertain("vault generation does not match pending generation"));
        }
        let Some(subject_ref) = tokens.subject_ref.clone() else {
            return Ok(ReconcileOutcome::HeldUncertain("pending vault entry lacks confirmed subject identity"));
        };
        let Some(cred_ver) = tokens.credential_version.clone() else {
            return Ok(ReconcileOutcome::HeldUncertain("pending vault entry lacks credential version"));
        };
        if !tokens.subject_inherited_ok {
            return Ok(ReconcileOutcome::HeldUncertain("pending vault entry has non-stable identity"));
        }
        let prep = PreparedGeneration { generation: rec.generation, grant_revision: rec.grant_revision, selector_revision: rec.selector_revision, default_slot: None };
        let identity = ProviderIdentity { subject_ref, provider_subject: tokens.provider_subject.clone(), inherited_ok: true };
        match self.activate_connection_generation(app, account, &prep, &identity, &cred_ver, tokens.account.clone(), "kernel").await? {
            Ok(()) => Ok(ReconcileOutcome::Activated { generation: rec.generation }),
            Err(_) => Ok(ReconcileOutcome::HeldUncertain("pending generation superseded during reconciliation")),
        }
    }

    /// Reconcile every `Pending` connection slot recorded in `State::connections`
    /// after a crash or restart (Revision 2 §2.0). Safe to call on boot and sweep.
    pub(crate) async fn reconcile_pending_connections(&self) {
        let pending: Vec<(String, String, String)> =
            self.read(|s| s.connections.pending_slots().into_iter().map(|(o, c, sl, _)| (o.to_string(), c.to_string(), sl.to_string())).collect());
        for (owner, connector, slot) in pending {
            let acct = account_ref_for_slot(&owner, &slot);
            match self.reconcile_pending_connection(&connector, &acct).await {
                Ok(ReconcileOutcome::Activated { generation }) => {
                    tracing::info!("reconciled pending connection {owner}/{connector}/{slot} at generation {generation}");
                }
                Ok(ReconcileOutcome::HeldUncertain(why)) => {
                    tracing::debug!("pending connection {owner}/{connector}/{slot} remains held: {why}");
                }
                Ok(ReconcileOutcome::NotPending) => {}
                Err(e) => {
                    tracing::warn!("pending connection reconciliation failed for {owner}/{connector}/{slot}: {e:#}");
                }
            }
        }
    }

    /// Resolve an explicit bound account slot for a kernel-fenced dispatch,
    /// verifying its `connection_generation` (or active lifecycle) is still
    /// `Active`. Never falls back to default-account resolution or silently
    /// maps an invalid slot string to `primary` (Revision 2 §2.0).
    pub(crate) fn resolve_bound_dispatch_account(&self, owner: &str, app: &str, slot: &str, expected_gen: Option<u64>) -> std::result::Result<AccountRef, String> {
        let acct = account_ref_strict(owner, slot)?;
        let err = self.read(|s| match expected_gen {
            Some(gen) => {
                if !s.connections.is_active_generation(owner, app, slot, gen) {
                    Some(format!("bound connection {app}/{slot} generation {gen} is no longer active"))
                } else {
                    None
                }
            }
            None => {
                if let Some(rec) = s.connections.get(owner, app, slot) {
                    if rec.lifecycle != crate::events::ConnectionLifecycle::Active {
                        Some(format!("bound connection {app}/{slot} is not active"))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        });
        if let Some(why) = err {
            return Err(why);
        }
        Ok(acct)
    }
}

fn account_ref_strict(owner: &str, slot: &str) -> std::result::Result<AccountRef, String> {
    if slot == crate::state::connections::PRIMARY_SLOT {
        return Ok(AccountRef::primary(owner));
    }
    let parsed = super::AccountSlot::parse(slot).ok_or_else(|| format!("invalid bound account slot `{slot}`"))?;
    Ok(AccountRef::new(super::SignInOwner::of_key(owner), Some(parsed)))
}

fn account_ref_for_slot(owner: &str, slot: &str) -> AccountRef {
    account_ref_strict(owner, slot).unwrap_or_else(|_| AccountRef::primary(owner))
}

#[cfg(test)]
#[path = "generation_tests.rs"]
mod tests;
