//! Boot reconciliation for pre-existing (legacy) vault credentials that lack
//! a `State::connections` generation row (Change 5 / R14).
//!
//! Runs idempotently on startup/sweep BEFORE the first poll so upgraded
//! installations never stall native observation with `"connection generation
//! not initialized"`, while keeping `subject_inherited_ok = false` whenever the
//! stored credential lacks a confirmed immutable provider subject (so strict
//! negative coverage cannot silently trust an unverified legacy identity).

use super::generation::{new_credential_version, ProviderIdentity};
use super::sign_in::Tokens;
use super::AccountRef;
use crate::kernel::Kernel;
use anyhow::Result;

/// Result of attempting to reconcile one legacy vault sign-in into `State::connections`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LegacyReconcile {
    /// Slot already has a `State::connections` record (Active, Pending, or Disconnected).
    AlreadyTracked,
    /// Vault entry was missing, malformed, or lapsed; skipped without activating.
    Skipped,
    /// Reconciled into an `Active` connection generation in `State::connections`.
    Activated { generation: u64, subject_inherited_ok: bool },
}

impl Kernel {
    /// Reconcile a single legacy vault sign-in (`app`, `account`) that has no
    /// row in `State::connections`. Vault I/O happens strictly outside the
    /// checked writer lock; prepare -> vault amend -> compare-and-activate.
    pub(crate) async fn reconcile_legacy_vault_connection(&self, app: &str, account: &AccountRef) -> Result<LegacyReconcile> {
        let owner = account.owner.key();
        let slot = account.slot_name().to_string();
        if self.read(|s| s.connections.get(&owner, app, &slot).is_some()) {
            return Ok(LegacyReconcile::AlreadyTracked);
        }

        let vault_name = account.name(app);
        let stored = self.connecting.store.get(&self.vault, &vault_name)?.and_then(|raw| serde_json::from_str::<Tokens>(raw.expose()).ok());
        let Some(tokens) = stored else {
            return Ok(LegacyReconcile::Skipped);
        };
        if tokens.lapsed {
            return Ok(LegacyReconcile::Skipped);
        }

        let identity = if let Some(subject_ref) = tokens.subject_ref.clone().filter(|s| !s.is_empty() && tokens.subject_inherited_ok) {
            ProviderIdentity { subject_ref, provider_subject: tokens.provider_subject.clone(), inherited_ok: true }
        } else if let Some(store) = tokens.store.as_deref().filter(|s| !s.is_empty()) {
            ProviderIdentity::from_stable_subject(format!("shopify|{}", store.to_ascii_lowercase()))
        } else {
            ProviderIdentity::ephemeral_unique()
        };
        let cred_ver = tokens.credential_version.clone().unwrap_or_else(new_credential_version);
        let shown = tokens.account.clone().or_else(|| tokens.store.clone());

        let prep = self.prepare_connection_generation(app, account, "kernel").await?;
        let gen = prep.generation;
        let id_ref = identity.subject_ref.clone();
        let prov_subj = identity.provider_subject.clone();
        let inherited_ok = identity.inherited_ok;
        let cred_c = cred_ver.clone();

        self.connecting.store.amend(&self.vault, &vault_name, |raw| {
            let mut t: Tokens = serde_json::from_str(raw)?;
            t.connection_generation = Some(gen);
            t.subject_ref = Some(id_ref.clone());
            t.provider_subject = prov_subj.clone();
            t.subject_inherited_ok = inherited_ok;
            t.credential_version = Some(cred_c.clone());
            Ok(serde_json::to_string(&t)?)
        })?;

        match self.activate_connection_generation(app, account, &prep, &identity, &cred_ver, shown, "kernel").await? {
            Ok(()) => Ok(LegacyReconcile::Activated { generation: gen, subject_inherited_ok: inherited_ok }),
            Err(_) => Ok(LegacyReconcile::AlreadyTracked),
        }
    }

    /// Scan all existing vault sign-ins and reconcile any legacy credentials
    /// that lack a `State::connections` generation row. Safe and idempotent to
    /// call at startup and sweep before polling.
    pub(crate) async fn reconcile_legacy_vault_connections(&self) {
        let sign_ins = match self.connecting.store.sign_ins(&self.vault, None, None) {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!("legacy vault reconciliation could not list sign-ins: {e:#}");
                return;
            }
        };
        for (app, account) in sign_ins {
            let owner = account.owner.key();
            let slot = account.slot_name();
            if self.read(|s| s.connections.get(&owner, &app, slot).is_some()) {
                continue;
            }
            match self.reconcile_legacy_vault_connection(&app, &account).await {
                Ok(LegacyReconcile::Activated { generation, subject_inherited_ok }) => {
                    tracing::info!("reconciled legacy vault connection {owner}/{app}/{slot} at generation {generation} (inherited_ok={subject_inherited_ok})");
                }
                Ok(LegacyReconcile::AlreadyTracked | LegacyReconcile::Skipped) => {}
                Err(e) => {
                    tracing::warn!("legacy vault reconciliation failed for {owner}/{app}/{slot}: {e:#}");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
