//! R14 — Legacy vault credential boot reconciliation tests.

use super::*;
use crate::admin_app::tests::server_with;
use crate::connectors::sign_in::{fresh_tokens, granted, Client};
use crate::events::ConnectionLifecycle;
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

fn legacy_tokens(access: &str, account: &str, lapsed: bool) -> Tokens {
    let answer = json!({
        "access_token": access,
        "refresh_token": "rt-legacy",
        "expires_in": 3600,
    });
    let client =
        Client { token_endpoint: "http://127.0.0.1:9/token".into(), revocation_endpoint: None, client_id: "cid".into(), client_secret: None, resource: String::new(), relay: None };
    let mut t = fresh_tokens(granted(&answer).unwrap(), client);
    t.account = Some(account.into());
    t.lapsed = lapsed;
    // Pre-versioning legacy token: no connection_generation or subject_ref.
    t.connection_generation = None;
    t.subject_ref = None;
    t.subject_inherited_ok = false;
    t
}

/// R14: Pre-existing vault credentials lacking a `State::connections` row are
/// reconciled idempotently on boot into an Active generation with
/// `subject_inherited_ok = false` when lacking confirmed immutable subject,
/// while lapsed credentials are skipped cleanly.
#[tokio::test]
async fn r14_legacy_vault_credentials_reconcile_idempotently_on_boot() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let active_acct = AccountRef::primary("mo");
    let lapsed_acct = AccountRef::primary("sam");

    // Seed pre-existing vault credentials directly (simulating pre-migration state).
    let active_raw = serde_json::to_string(&legacy_tokens("tok-mo", "mo@company.com", false)).unwrap();
    let lapsed_raw = serde_json::to_string(&legacy_tokens("tok-sam", "sam@company.com", true)).unwrap();
    s.k.vault.put(&active_acct.name("google"), &active_raw).unwrap();
    s.k.vault.put(&lapsed_acct.name("google"), &lapsed_raw).unwrap();

    assert!(s.k.read(|st| st.connections.get("mo", "google", "primary").is_none()));

    // First boot reconciliation activates mo's legacy token and skips sam's lapsed token.
    s.k.reconcile_legacy_vault_connections().await;

    let rec = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).expect("legacy active vault credential must reconcile into State::connections");
    assert_eq!(rec.lifecycle, ConnectionLifecycle::Active);
    assert_eq!(rec.generation, 1);
    assert!(!rec.subject_inherited_ok, "legacy token without immutable subject must not claim inherited_ok");
    assert!(rec.subject_ref.as_deref().is_some_and(|r| r.starts_with("conn_")));
    assert!(s.k.read(|st| st.connections.get("sam", "google", "primary").is_none()), "lapsed legacy credential must not activate");

    // Vault entry now carries the reconciled generation & credential_version.
    let updated_raw = s.k.vault.get(&active_acct.name("google")).unwrap().unwrap();
    let updated: Tokens = serde_json::from_str(updated_raw.expose()).unwrap();
    assert_eq!(updated.connection_generation, Some(1));
    assert_eq!(updated.subject_ref, rec.subject_ref);
    assert!(!updated.subject_inherited_ok);

    // Second reconciliation is strictly idempotent (does not bump generation).
    s.k.reconcile_legacy_vault_connections().await;
    let rec2 = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    assert_eq!(rec2.generation, 1);
}
