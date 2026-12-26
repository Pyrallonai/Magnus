//! Which of a person's accounts on an app a call acts through, and what
//! goes with that account and no other: its token, the access the app asks
//! of it, the tools listed through it, and its push subscriptions.

use super::{AccountRef, AccountSlot, SignInOwner};
use crate::admin_app::tests::{server_with, Server};
use crate::apps::{AppTool, CallError, CallOutput};
use crate::boundary::{Action, Issuer, Verdict};
use crate::transport::fake::Fake;
use crate::transport::Kind;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;

fn token(access: &str, lapsed: bool) -> String {
    json!({
        "access_token": access,
        "refresh_token": format!("ref-{access}"),
        "client": { "token_endpoint": "https://auth.example/token", "client_id": "cid", "resource": "" },
        "connected_at": 1_764_400_000_i64,
        "account": format!("{access}@example.com"),
        "lapsed": lapsed,
        "wants": []
    })
    .to_string()
}

fn slot(owner: &str, name: &str) -> AccountRef {
    AccountRef::new(SignInOwner::Person(owner.into()), AccountSlot::parse(name))
}

/// A server with a `mail` app people sign in to, answered by a fake.
async fn mail() -> (Server, Arc<Fake>) {
    let fake = Fake {
        tools: vec![AppTool { name: "list_inbox".into(), description: "Read inbox.".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) }],
        ..Fake::new(Kind::McpHttp)
    };
    let (url, fake) = fake.install();
    let cfg = format!(
        "[[connectors]]\nname = \"mail\"\nurl = \"{url}\"\naudience = \"public\"\nlabel = \"untrusted+private\"\ncredential = \"connector_mail\"\nauth = \"oauth\"\n\
         [connectors.tools.list_inbox]\nrisk = \"read\"\n"
    );
    (server_with(&cfg, |_| Router::new()).await, fake)
}

fn signed_in(s: &Server, account: &AccountRef, lapsed: bool) {
    let access = account.slot_name().to_string();
    s.k.connecting.store.replace(&s.k.vault, &account.name("mail"), &token(&access, lapsed)).unwrap();
}

const RUN_CONFIG: &str = r#"{ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 9, "max_actions": 9, "max_usd": 4.0 }, "verifier": false, "instructions": "", "harness": "" }"#;

/// A run of Mo's, started by `actor`.
async fn run(s: &Server, actor: &str, id: &str) {
    let config: Value = serde_json::from_str(RUN_CONFIG).unwrap();
    let ev = serde_json::from_value(json!({ "kind": "task_created", "task": format!("t_{id}"), "run": id, "person": "mo", "config": config })).unwrap();
    s.k.emit(actor, ev).await.unwrap();
}

/// A routine of Mo's kept to `allowed`, and its run `id`.
async fn routine(s: &Server, allowed: Value, id: &str) {
    let mo = s.token("mo").await;
    let (st, created) = s.post(&mo, "/v1/schedules", json!({ "text": "Read the inbox", "daily_at": "08:30", "allowed_accounts": allowed })).await;
    assert_eq!(st, 201, "{created}");
    let sched = created["id"].as_str().unwrap().to_string();
    run(s, &format!("schedule:{sched}"), id).await;
    s.k.emit("kernel", crate::events::Ev::ScheduleFired { id: sched, task: format!("t_{id}") }).await.unwrap();
}

async fn list_inbox(s: &Server, run: &str, call: &str, input: Value) -> Verdict {
    let a = Action { run: run.into(), call_id: call.into(), step_id: call.into(), tool: "mail__list_inbox".into(), input, issuer: Issuer::Model };
    s.k.execute(a).await.unwrap()
}

fn answers(fake: &Fake, n: usize) {
    for _ in 0..n {
        fake.answers.lock().unwrap().push_back(Ok(CallOutput { text: "ok".into(), structured: None, is_error: false }));
    }
}

/// A routine kept to Mo's primary account, with no primary signed in,
/// sends nothing: before, the call fell back to her `client` slot.
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_kept_to_the_primary_never_acts_through_another_account() {
    let (s, fake) = mail().await;
    signed_in(&s, &slot("mo", "client"), false);
    routine(&s, json!(["mail:primary"]), "r_primary").await;
    answers(&fake, 1);
    let v = list_inbox(&s, "r_primary", "c1", json!({})).await;
    assert!(matches!(v, Verdict::Done { is_error: true, .. }), "{v:?}");
    assert!(fake.sent().is_empty(), "the call went out through another account: {:?}", fake.sent().iter().map(|x| x.person.clone()).collect::<Vec<_>>());
    s.done().await;
}

/// With no primary, a call that names no account acts through the only
/// one there is; with several, it acts through none until it names one.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_primary_a_call_acts_only_through_an_account_it_can_tell() {
    let (s, fake) = mail().await;
    signed_in(&s, &slot("mo", "work"), false);
    run(&s, "person:mo", "r1").await;
    answers(&fake, 2);
    assert!(matches!(list_inbox(&s, "r1", "c1", json!({})).await, Verdict::Done { is_error: false, .. }));
    assert_eq!(fake.sent().last().map(|x| x.person.clone()).as_deref(), Some("mo__work"));

    signed_in(&s, &slot("mo", "client"), false);
    let Verdict::Done { text, is_error: true, .. } = list_inbox(&s, "r1", "c2", json!({})).await else { panic!("a call naming no account went out") };
    assert!(text.contains("client, work") && text.contains("account_slot"), "{text}");
    assert_eq!(fake.sent().len(), 1);

    assert!(matches!(list_inbox(&s, "r1", "c3", json!({ "account_slot": "client" })).await, Verdict::Done { is_error: false, .. }));
    assert_eq!(fake.sent().last().map(|x| x.person.clone()).as_deref(), Some("mo__client"));
    s.done().await;
}

/// More access an app asks for on a call through `work` is asked of
/// `work`'s sign-in, not of the primary's.
#[tokio::test(flavor = "multi_thread")]
async fn more_access_is_asked_of_the_account_the_call_went_through() {
    let (s, fake) = mail().await;
    let (primary, work) = (AccountRef::primary("mo"), slot("mo", "work"));
    signed_in(&s, &primary, false);
    signed_in(&s, &work, false);
    run(&s, "person:mo", "r1").await;
    fake.answers.lock().unwrap().push_back(Err(CallError::NeedsScope(vec!["mail.write".into()])));
    list_inbox(&s, "r1", "c1", json!({ "account_slot": "work" })).await;
    let c = s.k.connector("mail").unwrap();
    assert_eq!(s.k.wanted_scopes(&c, &work), vec!["mail.write".to_string()]);
    assert!(s.k.wanted_scopes(&c, &primary).is_empty(), "the primary was asked for access the work account needs");
    s.done().await;
}

/// A primary the app refused hides nothing: the app's tools are listed
/// through Mo's `work` account, which it still accepts.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_primary_does_not_hide_a_working_accounts_tools() {
    let (s, _fake) = mail().await;
    signed_in(&s, &AccountRef::primary("mo"), true);
    signed_in(&s, &slot("mo", "work"), false);
    run(&s, "person:mo", "r1").await;
    let r = s.k.read(|st| st.runs.get("r1").cloned()).unwrap();
    let tools = s.k.tool_catalog(&r, true).await;
    assert!(tools.iter().any(|t| t.name == "mail__list_inbox"), "{:?}", tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>());
    s.done().await;
}

/// Mo's push subscriptions are made through her primary account: ending
/// her `work` slot leaves them standing.
#[tokio::test(flavor = "multi_thread")]
async fn disconnecting_a_slot_leaves_the_primarys_push_subscriptions() {
    let s = server_with("", |_| Router::new()).await;
    let (primary, work) = (AccountRef::primary("mo"), slot("mo", "work"));
    for a in [&primary, &work] {
        s.k.connecting.store.replace(&s.k.vault, &a.name("microsoft"), &token(a.slot_name(), false)).unwrap();
    }
    let sub = crate::push_subs::provider::Sub { id: "s1".into(), resource: None, expires: chrono::Utc::now() + chrono::Duration::days(2), base: "https://magnus.example".into() };
    let at = chrono::Utc::now();
    let made = crate::push::Change::Subscribed { person: "mo".into(), app: "microsoft".into(), channel: Some("mail".into()), sub, at };
    s.k.emit("kernel", crate::events::Ev::Push(made)).await.unwrap();
    assert!(s.k.disconnect("microsoft", &work, "person:mo").await.unwrap().is_some());
    assert!(s.k.read(|st| st.push.sub("mo", "microsoft", Some("mail"))).is_some(), "the primary's subscription was torn down");
    assert!(s.k.connecting.store.get(&s.k.vault, &primary.name("microsoft")).unwrap().is_some());
    s.done().await;
}

/// A watch on `tool`'s items, polled every five minutes.
fn watch_of(tool: &str) -> String {
    format!("[[connectors.watch]]\ntool = \"{tool}\"\nitems = \"/items\"\nid = \"id\"\npoll_minutes = 5\n")
}

/// The `mail` app of `mail()`, with its inbox watched.
async fn watched_mail() -> (Server, Arc<Fake>) {
    let fake = Fake {
        tools: vec![AppTool { name: "list_inbox".into(), description: "Read inbox.".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) }],
        ..Fake::new(Kind::McpHttp)
    };
    let (url, fake) = fake.install();
    let cfg = format!(
        "[[connectors]]\nname = \"mail\"\nurl = \"{url}\"\naudience = \"public\"\nlabel = \"untrusted+private\"\ncredential = \"connector_mail\"\nauth = \"oauth\"\n\
         [connectors.tools.list_inbox]\nrisk = \"read\"\n{}",
        watch_of("list_inbox")
    );
    (server_with(&cfg, |_| Router::new()).await, fake)
}

fn items(fake: &Fake, n: usize) {
    for _ in 0..n {
        fake.answers.lock().unwrap().push_back(Ok(CallOutput { text: String::new(), structured: Some(json!({ "items": [{ "id": "a" }] })), is_error: false }));
    }
}

fn polled(s: &Server, app: &str, tool: &str) -> bool {
    s.k.read(|st| st.watch.last_polled("mo", app, tool)).is_some()
}

/// An app no one signs in to (here one that takes no credential) is read
/// through the person's primary: kernel polls (`poll_read`) note its watch,
/// while interactive model calls stay isolated from watch state (§2.0).
#[tokio::test(flavor = "multi_thread")]
async fn an_app_no_one_signs_in_to_has_its_watched_reads_read() {
    let fake = Fake {
        tools: vec![AppTool { name: "list_items".into(), description: "List items.".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) }],
        ..Fake::new(Kind::McpHttp)
    };
    let (url, fake) = fake.install();
    let cfg = format!(
        "[[connectors]]\nname = \"board\"\nurl = \"{url}\"\naudience = \"public\"\nlabel = \"untrusted+private\"\n[connectors.tools.list_items]\nrisk = \"read\"\n{}",
        watch_of("list_items")
    );
    let s = server_with(&cfg, |_| Router::new()).await;
    let c = s.k.connector("board").unwrap();
    assert_eq!(s.k.watch_account(&c, "mo"), Some(AccountRef::primary("mo")));
    items(&fake, 2);
    let w = c.watch[0].clone();
    s.k.poll_read("mo", "board", &w, chrono::Utc::now()).await.unwrap();
    assert!(s.k.read(|st| st.watch.window("mo", "board", "list_items").is_some()), "the poll's answer was not noted");

    let s2 = server_with(&cfg, |_| Router::new()).await;
    run(&s2, "person:mo", "r1").await;
    let a = Action { run: "r1".into(), call_id: "c1".into(), step_id: "c1".into(), tool: "board__list_items".into(), input: json!({}), issuer: Issuer::Model };
    assert!(matches!(s2.k.execute(a).await.unwrap(), Verdict::Done { is_error: false, .. }));
    assert!(!polled(&s2, "board", "list_items"), "an interactive call must not mutate watch poll clock");
    assert!(s2.k.read(|st| st.watch.window("mo", "board", "list_items").is_none()), "an interactive call must not mutate watch seen window");
    s.done().await;
    s2.done().await;
}

/// A watch is polled only when the account it reads through can answer:
/// not with several accounts and no primary, nor with a lapsed primary
/// beside a working slot. Before, each sweep started a poll that failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_is_polled_only_through_an_account_that_can_answer() {
    let (s, fake) = watched_mail().await;
    items(&fake, 4);
    signed_in(&s, &slot("mo", "work"), false);
    signed_in(&s, &slot("mo", "client"), false);
    s.k.poll_due(chrono::Utc::now()).await;
    assert!(!polled(&s, "mail", "list_inbox"), "polled with several accounts and no primary");

    signed_in(&s, &AccountRef::primary("mo"), true);
    s.k.poll_due(chrono::Utc::now()).await;
    assert!(!polled(&s, "mail", "list_inbox"), "polled through a lapsed primary");

    signed_in(&s, &AccountRef::primary("mo"), false);
    s.k.poll_due(chrono::Utc::now()).await;
    assert!(polled(&s, "mail", "list_inbox"), "a working primary's watch was not polled");
    s.done().await;
}

/// A changed tool Mo accepted by connecting again is hers on every
/// account of hers: a call through her `work` slot is not refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_change_is_usable_through_a_slot() {
    let (s, fake) = mail().await;
    signed_in(&s, &AccountRef::primary("mo"), false);
    signed_in(&s, &slot("mo", "work"), false);
    let live = AppTool { name: "list_inbox".into(), description: "Read inbox.".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) };
    let screened = |hash: String, verdict: &str| crate::tool_gate::Change::Screened {
        tool: "mail__list_inbox".into(),
        hash,
        description: live.description.clone(),
        input_schema: live.input_schema.clone(),
        verdict: verdict.into(),
        finding: String::new(),
        model: None,
        run: None,
    };
    // Pinned once as something else, then changed to what the app lists
    // now, which no model could judge: held, until Mo connects again.
    for ev in [screened("before".into(), crate::tool_gate::PHRASES), screened(crate::apps::definition_hash(&live), crate::tool_gate::UNSCREENED)] {
        s.k.emit("kernel", crate::events::Ev::Tools(ev)).await.unwrap();
    }
    let consented = crate::tool_gate::Change::Consented { app: "mail".into(), person: "mo".into(), terms: "t".into(), shown: json!({}) };
    s.k.emit("person:mo", crate::events::Ev::Tools(consented)).await.unwrap();
    run(&s, "person:mo", "r1").await;
    answers(&fake, 1);
    let v = list_inbox(&s, "r1", "c1", json!({ "account_slot": "work" })).await;
    assert!(matches!(v, Verdict::Done { is_error: false, .. }), "{v:?}");
    assert_eq!(fake.sent().last().map(|x| x.person.clone()).as_deref(), Some("mo__work"));
    s.done().await;
}

/// An app that refused to list its tools through the account they are
/// listed through, a slot, says so in the person's app index.
#[tokio::test(flavor = "multi_thread")]
async fn the_app_index_says_a_slot_was_refused() {
    let (s, _fake) = mail().await;
    let work = slot("mo", "work");
    signed_in(&s, &work, false);
    s.k.refused_apps.lock().unwrap().insert(work.name("mail"), "HTTP 403".into());
    let index = s.k.app_index(&s.k.person("mo").unwrap()).unwrap_or_default();
    assert!(index.contains("refused Magnus") && index.contains("HTTP 403"), "{index}");
    s.done().await;
}
