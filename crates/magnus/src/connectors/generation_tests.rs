//! S14 — Connection generation lifecycle, refresh rotation, default-account switch,
//! revocation during verification, crash reconciliation, and erasure tests.

use super::*;
use crate::admin_app::tests::server_with;
use crate::connectors::sign_in::{fresh_tokens, granted, Client};
use crate::connectors::{AccountRef, AccountSlot, SignInOwner};
use base64::Engine;
use serde_json::json;

const CFG: &str = r#"
[[connectors]]
name = "google"
url = "https://mail.example/mcp"
credential = "connector_google"
auth = "oauth"
audience = "public"
label = "private+untrusted"

[web]
allow_private_networks = true
"#;

fn fake_id_token(iss: &str, tid: &str, sub: &str, email: &str) -> String {
    let head = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let claims = json!({ "iss": iss, "tid": tid, "sub": sub, "email": email });
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("{head}.{body}.")
}

fn client(token_endpoint: &str) -> Client {
    Client { token_endpoint: token_endpoint.into(), revocation_endpoint: None, client_id: "cid".into(), client_secret: None, resource: String::new(), relay: None }
}

fn tokens_with_oidc(access: &str, iss: &str, tid: &str, sub: &str, email: &str) -> Tokens {
    let answer = json!({
        "access_token": access,
        "refresh_token": "rt-1",
        "expires_in": 3600,
        "id_token": fake_id_token(iss, tid, sub, email),
    });
    fresh_tokens(granted(&answer).unwrap(), client("http://127.0.0.1:9/token"))
}

fn tokens_without_subject(access: &str, label: &str) -> Tokens {
    let answer = json!({
        "access_token": access,
        "refresh_token": "rt-1",
        "expires_in": 3600,
    });
    let mut t = fresh_tokens(granted(&answer).unwrap(), client("http://127.0.0.1:9/token"));
    t.account = Some(label.into());
    t
}

/// S14a: Replacing a connection with the same label in the same second advances
/// generation and invalidates the old generation; obsolete callbacks cannot reactivate.
#[tokio::test]
async fn s14_replace_same_label_and_second_advances_generation_and_blocks_obsolete_callback() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");

    let t1 = tokens_with_oidc("acc-1", "https://accounts.google.com", "t1", "sub-1", "sam@work.com");
    s.k.keep_sign_in("google", &primary, t1).await.unwrap();
    let rec1 = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(rec1.generation, 1);
    assert_eq!(rec1.lifecycle, ConnectionLifecycle::Active);
    assert!(rec1.subject_inherited_ok);
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 1)));

    // Immediate replacement in the same second with the exact same display label.
    let t2 = tokens_with_oidc("acc-2", "https://accounts.google.com", "t1", "sub-1", "sam@work.com");
    s.k.keep_sign_in("google", &primary, t2).await.unwrap();
    let rec2 = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(rec2.generation, 2);
    assert_eq!(rec2.grant_revision, 2);
    assert_eq!(rec2.lifecycle, ConnectionLifecycle::Active);
    assert_ne!(rec2.credential_version, rec1.credential_version);
    assert!(!s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 1)));
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 2)));

    // An obsolete login callback trying to activate generation 1 is rejected.
    let stale_prep = PreparedGeneration { generation: 1, grant_revision: 1, selector_revision: 1, default_slot: None };
    let id = ProviderIdentity::from_stable_subject("oidc|https://accounts.google.com|t1|sub-1".into());
    let res = s.k.activate_connection_generation("google", &primary, &stale_prep, &id, "cred_old", Some("sam@work.com".into()), "person:mo").await.unwrap();
    assert_eq!(res, Err(GenerationConflict::Superseded { expected: 1, current: Some(2) }));
}

/// S14b: Switching the default account bumps `selector_revision` (invalidating
/// selector-dependent bindings) while explicit unrelated slots keep their own
/// generation untouched.
#[tokio::test]
async fn s14_switch_default_invalidates_selector_bindings_while_explicit_slots_stay_independent() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    let work = AccountRef::new(SignInOwner::Person("mo".into()), Some(AccountSlot::parse("work").unwrap()));
    let personal = AccountRef::new(SignInOwner::Person("mo".into()), Some(AccountSlot::parse("personal").unwrap()));

    s.k.keep_sign_in("google", &primary, tokens_with_oidc("a1", "https://accounts.google.com", "t1", "s1", "p@work.com")).await.unwrap();
    s.k.keep_sign_in("google", &work, tokens_with_oidc("a2", "https://accounts.google.com", "t1", "s2", "w@work.com")).await.unwrap();
    s.k.keep_sign_in("google", &personal, tokens_with_oidc("a3", "https://accounts.google.com", "t2", "s3", "me@home.com")).await.unwrap();

    let sel_before = s.k.read(|st| st.connections.selector_revision("mo", "google"));
    let personal_before = s.k.read(|st| st.connections.get("mo", "google", "personal").cloned()).unwrap();
    assert_eq!(s.k.read(|st| st.connections.default_slot("mo", "google").map(str::to_string)).as_deref(), Some("primary"));

    let sel_after = s.k.switch_default_account("google", "mo", "work", "person:mo").await.unwrap();
    assert!(sel_after > sel_before, "switching default must bump selector_revision");
    assert_eq!(s.k.read(|st| st.connections.default_slot("mo", "google").map(str::to_string)).as_deref(), Some("work"));
    assert_eq!(s.k.default_account("google", "mo").as_ref().map(AccountRef::slot_name), Some("work"));

    // Explicit unrelated slot `personal` is completely unaffected.
    let personal_after = s.k.read(|st| st.connections.get("mo", "google", "personal").cloned()).unwrap();
    assert_eq!(personal_after.generation, personal_before.generation);
    assert_eq!(personal_after.credential_version, personal_before.credential_version);
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "personal", personal_before.generation)));
}

/// S14c: Verified refresh for the same principal/slot rotates `credential_version`
/// without resetting `generation`, while a changed provider subject is rejected.
#[tokio::test]
async fn s14_refresh_rotates_credential_version_without_resetting_generation_and_rejects_subject_change() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    s.k.keep_sign_in("google", &primary, tokens_with_oidc("a1", "https://accounts.google.com", "t1", "sub-1", "sam@work.com")).await.unwrap();
    let before = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();

    // Same principal refresh: rotates credential_version, preserves generation and grant_revision.
    let same_id = ProviderIdentity::from_stable_subject("oidc|https://accounts.google.com|t1|sub-1".into());
    let new_cred = new_credential_version();
    let ok = s.k.rotate_credential_version("google", &primary, before.generation, &new_cred, Some(&same_id), "kernel").await.unwrap();
    assert_eq!(ok, Ok(()));
    let after = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.grant_revision, before.grant_revision);
    assert_eq!(after.credential_version.as_deref(), Some(new_cred.as_str()));
    assert_ne!(after.credential_version, before.credential_version);

    // Different principal on refresh: rejected with SubjectChanged, state untouched.
    let wrong_id = ProviderIdentity::from_stable_subject("oidc|https://accounts.google.com|t1|sub-EVIL".into());
    let err = s.k.rotate_credential_version("google", &primary, before.generation, "cred_bad", Some(&wrong_id), "kernel").await.unwrap();
    assert_eq!(err, Err(GenerationConflict::SubjectChanged));
}

/// S14d: Disconnect commits a tombstone before credential cleanup, immediately
/// invalidating active verification/dispatch on the prior generation.
#[tokio::test]
async fn s14_revoke_during_verification_invalidates_prior_generation_immediately() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    let work = AccountRef::new(SignInOwner::Person("mo".into()), Some(AccountSlot::parse("work").unwrap()));
    s.k.keep_sign_in("google", &primary, tokens_with_oidc("a1", "https://accounts.google.com", "t1", "s1", "p@work.com")).await.unwrap();
    s.k.keep_sign_in("google", &work, tokens_with_oidc("a2", "https://accounts.google.com", "t1", "s2", "w@work.com")).await.unwrap();

    let primary_gen = s.k.read(|st| st.connections.get("mo", "google", "primary").unwrap().generation);
    let work_gen = s.k.read(|st| st.connections.get("mo", "google", "work").unwrap().generation);

    // Disconnect primary: commits tombstone advancing generation and marking Disconnected.
    assert!(s.k.disconnect("google", &primary, "person:mo").await.unwrap().is_some());
    let disc = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(disc.lifecycle, ConnectionLifecycle::Disconnected);
    assert!(disc.generation > primary_gen);
    assert!(!s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", primary_gen)));
    assert!(s.k.read(|st| st.connections.is_held("mo", "google", "primary")));

    // Unrelated slot `work` remains Active at its original generation.
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "work", work_gen)));
}

/// S14e: Crash between prepare, vault write, and activation holds verification
/// while identity is uncertain, and activates only when vault matches the exact
/// pending generation with confirmed stable identity.
#[tokio::test]
async fn s14_crash_between_prepare_vault_and_activation_holds_until_reconciled() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");

    // Start from an active generation 1.
    s.k.keep_sign_in("google", &primary, tokens_with_oidc("a1", "https://accounts.google.com", "t1", "s1", "p@work.com")).await.unwrap();
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 1)));

    // Simulate crash right after prepare (generation 2 Pending, vault still has generation 1).
    let prep = s.k.prepare_connection_generation("google", &primary, "person:mo").await.unwrap();
    assert_eq!(prep.generation, 2);
    // Generation 1 is immediately invalidated and slot is held!
    assert!(!s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 1)));
    assert!(s.k.read(|st| st.connections.is_held("mo", "google", "primary")));

    // Reconciliation sees vault still has gen 1 != pending gen 2 -> remains HeldUncertain.
    let r1 = s.k.reconcile_pending_connection("google", &primary).await.unwrap();
    assert!(matches!(r1, ReconcileOutcome::HeldUncertain(_)));
    assert!(s.k.read(|st| st.connections.is_held("mo", "google", "primary")));

    // Now simulate crash right AFTER vault write for gen 2 with confirmed stable identity, BEFORE activation.
    let mut t2 = tokens_with_oidc("a2", "https://accounts.google.com", "t1", "s1", "p@work.com");
    t2.connection_generation = Some(2);
    t2.credential_version = Some("cred_recovered".into());
    s.k.connecting.store.replace(&s.k.vault, &primary.name("google"), &serde_json::to_string(&t2).unwrap()).unwrap();

    let r2 = s.k.reconcile_pending_connection("google", &primary).await.unwrap();
    assert_eq!(r2, ReconcileOutcome::Activated { generation: 2 });
    assert!(s.k.read(|st| st.connections.is_active_generation("mo", "google", "primary", 2)));
}

/// S14f: Providers without a stable subject get unique ephemeral connection IDs
/// and cannot inherit coverage; provider subject + label live in erasable content.
#[tokio::test]
async fn s14_no_stable_subject_prohibits_inherited_coverage_and_content_strips_cleanly() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");

    s.k.keep_sign_in("google", &primary, tokens_without_subject("a1", "sam@work.com")).await.unwrap();
    let rec1 = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert!(!rec1.subject_inherited_ok);
    assert!(rec1.subject_ref.as_deref().unwrap_or_default().starts_with("conn_"));

    s.k.keep_sign_in("google", &primary, tokens_without_subject("a2", "sam@work.com")).await.unwrap();
    let rec2 = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert!(!rec2.subject_inherited_ok);
    assert_ne!(rec1.subject_ref, rec2.subject_ref, "unique connection ID per authorization when provider gives no stable subject");

    // Verify erasable content split for ConnectionChanged.
    let ev = Ev::ConnectionChanged(ConnectionChangedPayload {
        v: 1,
        owner: "mo".into(),
        connector: "google".into(),
        slot: "primary".into(),
        generation: 3,
        lifecycle: ConnectionLifecycle::Active,
        subject_ref: Some("subj_abc".into()),
        credential_version: Some("cred_1".into()),
        grant_revision: 3,
        selector_revision: 1,
        subject_inherited_ok: true,
        default_slot: Some("primary".into()),
        provider_subject: Some("oidc|https://accounts.google.com|t1|sub-secret".into()),
        account_label: Some("sam@work.com".into()),
    });
    let (record, content) = crate::log::split(serde_json::to_value(&ev).unwrap());
    assert!(record.get("provider_subject").is_none());
    assert!(record.get("account_label").is_none());
    let body = content.unwrap().body;
    assert_eq!(body["provider_subject"], "oidc|https://accounts.google.com|t1|sub-secret");
    assert_eq!(body["account_label"], "sam@work.com");
    assert!(serde_json::from_value::<Ev>(record).is_ok(), "stripped ConnectionChanged must replay cleanly");
}

#[tokio::test]
async fn boot_reconcile_pending_connections_and_default_account_route_work_end_to_end() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    let work = AccountRef::new(super::super::SignInOwner::Person("mo".into()), super::super::AccountSlot::parse("work"));

    // 1. Simulate crash after vault write for Pending slot; reconcile_pending_connections activates it.
    let prep = s.k.prepare_connection_generation("google", &primary, "person:mo").await.unwrap();
    let mut tok = tokens_with_oidc("a_boot", "https://accounts.google.com", "t1", "sub-boot", "mo@work.com");
    tok.connection_generation = Some(prep.generation);
    tok.credential_version = Some("cred_boot".into());
    let raw = serde_json::to_string(&tok).unwrap();
    s.k.connecting.store.replace(&s.k.vault, &primary.name("google"), &raw).unwrap();
    s.k.reconcile_pending_connections().await;
    let rec = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(rec.lifecycle, ConnectionLifecycle::Active, "reconcile_pending_connections must activate valid pending vault entry");

    // 2. Connect second slot and switch default via PUT /v1/connectors/google/default-account.
    s.k.keep_sign_in("google", &work, tokens_with_oidc("a_work", "https://accounts.google.com", "t1", "sub-work", "mo@other.com")).await.unwrap();
    let sel_before = s.k.read(|st| st.connections.selector_revision("mo", "google"));
    let tok_mo = s.token("mo").await;
    let (st, body) = s.call(&tok_mo, reqwest::Method::PUT, "/v1/connectors/google/default-account", Some(json!({ "slot": "work" }))).await;
    assert_eq!(st, reqwest::StatusCode::OK, "default-account switch failed: {body}");
    assert_eq!(body["slot"], "work");
    assert!(body["selector_revision"].as_u64().unwrap_or(0) > sel_before);
    assert_eq!(s.k.read(|st| st.connections.default_slot("mo", "google").map(String::from)), Some("work".into()));
}
