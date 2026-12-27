//! Unit tests for observation bindings, capability intersection, checked
//! `FeedAdvancedV1` commits, deduplication, gap preservation, and erasure.

use super::*;
use crate::admin_app::tests::server_with;
use crate::config::{ObservationDescriptor, Watch};
use crate::connectors::sign_in::{fresh_tokens, granted, Client};
use crate::connectors::AccountRef;
use base64::Engine;
use magnus_brokered_kit::observe::{ADAPTER_GMAIL_HISTORY_V1, ADAPTER_GRAPH_MESSAGES_DELTA_V1, PROTOCOL_V1};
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

fn gmail_desc(selector: serde_json::Value) -> ObservationDescriptor {
    ObservationDescriptor {
        source_id: "gmail_inbox".into(),
        protocol_version: PROTOCOL_V1.into(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        resource_selector: selector,
        identity_field: "object_id".into(),
        revision_field: "revision".into(),
        direction_field: "direction".into(),
        receipt_time_field: "received_at".into(),
        pagination: "history_replay".into(),
        supported_predicates: vec!["discovery".into(), "positive_reply".into(), "strict_negative_absence".into()],
    }
}

fn sample_change(id: &str, rev: &str, timing: &str) -> ChangeV1 {
    ChangeV1 {
        object_id: id.into(),
        revision: rev.into(),
        change_kind: "created".into(),
        thread_id: Some("t1".into()),
        internet_message_id: Some("<m1@example.com>".into()),
        in_reply_to: None,
        references: vec![],
        direction: "inbound".into(),
        from: Some("alice@example.com".into()),
        to: vec!["mo@example.com".into()],
        cc: vec![],
        reply_to: vec![],
        received_at: Some("2026-12-24T12:00:00Z".into()),
        timing_precision: timing.into(),
        folder_or_labels: vec!["INBOX".into()],
        subject: Some("Hello".into()),
        snippet: Some("Hi".into()),
        is_draft: false,
    }
}

#[test]
fn feed_key_canonicalizes_selector_and_ignores_pagination_tokens() {
    let d1 = gmail_desc(json!({ "b": 2, "a": 1, "pageToken": "tok-1", "cursor": "c1" }));
    let d2 = gmail_desc(json!({ "a": 1, "b": 2, "pageToken": "tok-99", "@odata.nextLink": "https://graph.microsoft.com/x" }));
    let d_other_folder = gmail_desc(json!({ "a": 1, "b": 3 }));

    let k1 = FeedKey::from_descriptor("mo", "google", "primary", 1, "subj_1", &d1);
    let k2 = FeedKey::from_descriptor("mo", "google", "primary", 1, "subj_1", &d2);
    let k_gen2 = FeedKey::from_descriptor("mo", "google", "primary", 2, "subj_1", &d1);
    let k_folder = FeedKey::from_descriptor("mo", "google", "primary", 1, "subj_1", &d_other_folder);

    assert_eq!(k1.binding_id(), k2.binding_id(), "pagination and key order must not alter FeedKey");
    assert_ne!(k1.binding_id(), k_gen2.binding_id(), "new connection generation must produce a distinct FeedKey");
    assert_ne!(k1.binding_id(), k_folder.binding_id(), "different selector must produce a distinct FeedKey");
}

#[test]
fn capability_matrix_certifies_gmail_history_and_rejects_eventual_delta() {
    let advertised = vec!["discovery".into(), "positive_reply".into(), "strict_negative_absence".into()];
    let gmail_preds = effective_predicates(ADAPTER_GMAIL_HISTORY_V1, &advertised, true);
    let graph_preds = effective_predicates(ADAPTER_GRAPH_MESSAGES_DELTA_V1, &advertised, true);
    assert!(gmail_preds.contains(&Predicate::Discovery) && gmail_preds.contains(&Predicate::PositiveReply));
    assert!(gmail_preds.contains(&Predicate::StrictNegativeAbsence), "gmail_history_v1 is certified for strict negative absence");
    assert!(graph_preds.contains(&Predicate::Discovery) && graph_preds.contains(&Predicate::PositiveReply));
    assert!(!graph_preds.contains(&Predicate::StrictNegativeAbsence), "graph eventual_delta must not certify strict negative absence");
    assert!(effective_predicates(ADAPTER_GMAIL_HISTORY_V1, &advertised, false).is_empty(), "revoked grant yields no predicates");

    let complete_gmail = ObservationPageV1 {
        feed_ref: "feed_g".into(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        observed_start: "2026-12-24T12:00:00Z".into(),
        observed_finish: "2026-12-24T12:00:01Z".into(),
        changes: vec![sample_change("m1", "100", "millisecond")],
        continuation_ref: None,
        terminal_cursor_ref: Some("hist-100".into()),
        gaps: vec![],
        complete: true,
        completeness_basis: "history_replay_complete".into(),
        provider_sequence: Some("100".into()),
    };
    assert!(page_satisfies_strict_absence(&complete_gmail), "clean gap-free history_replay_complete Gmail page certifies strict absence");

    let mut ambiguous_gmail = complete_gmail.clone();
    ambiguous_gmail.changes = vec![sample_change("m2", "101", "ambiguous_import")];
    assert!(!page_satisfies_strict_absence(&ambiguous_gmail), "ambiguous_import timing must reject strict absence");

    let mut wrong_basis_gmail = complete_gmail;
    wrong_basis_gmail.completeness_basis = "eventual_delta".into();
    assert!(!page_satisfies_strict_absence(&wrong_basis_gmail), "eventual_delta basis must reject strict absence even on Gmail");

    let complete_delta = ObservationPageV1 {
        feed_ref: "feed_1".into(),
        adapter_kind: ADAPTER_GRAPH_MESSAGES_DELTA_V1.into(),
        observed_start: "2026-12-24T12:00:00Z".into(),
        observed_finish: "2026-12-24T12:00:01Z".into(),
        changes: vec![],
        continuation_ref: None,
        terminal_cursor_ref: Some("delta-1".into()),
        gaps: vec![],
        complete: true,
        completeness_basis: "eventual_delta".into(),
        provider_sequence: None,
    };
    assert!(!page_satisfies_strict_absence(&complete_delta), "complete delta alone never certifies strict negative absence");
}

#[test]
fn watch_fault_rejects_duplicate_source_id_and_unknown_protocol_version() {
    let class = |t: &str| (t == "list_a" || t == "list_b").then(|| "read".into());
    let valid_obs = gmail_desc(json!({ "scope": "inbox" }));
    let w1 = Watch { tool: "list_a".into(), items: "/threads".into(), id: "thread_id".into(), poll_minutes: Some(5), input: None, observation: Some(valid_obs.clone()) };
    assert_eq!(crate::watch_reads::fault("google", std::slice::from_ref(&w1), class), None);

    // Duplicate source_id across two watches on the same connector.
    let w2 = Watch { tool: "list_b".into(), items: "/threads".into(), id: "thread_id".into(), poll_minutes: Some(5), input: None, observation: Some(valid_obs.clone()) };
    assert!(crate::watch_reads::fault("google", &[w1.clone(), w2], class).is_some());

    // Unknown protocol_version.
    let mut bad_proto = valid_obs.clone();
    bad_proto.protocol_version = "v99".into();
    let w_bad_proto = Watch { observation: Some(bad_proto), ..w1.clone() };
    assert!(crate::watch_reads::fault("google", &[w_bad_proto], class).is_some());

    // Unknown adapter_kind.
    let mut bad_adapter = valid_obs;
    bad_adapter.adapter_kind = "unknown_adapter".into();
    let w_bad_adapter = Watch { observation: Some(bad_adapter), ..w1 };
    assert!(crate::watch_reads::fault("google", &[w_bad_adapter], class).is_some());
}

#[tokio::test]
async fn checked_feed_advance_enforces_generation_cursor_dedup_gaps_and_erasure() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    let head = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"iss":"https://accounts.google.com","sub":"sub-1","email":"mo@work.com"}"#);
    let ans = json!({ "access_token": "tok", "refresh_token": "rt", "expires_in": 3600, "id_token": format!("{head}.{claims}.") });
    let client =
        Client { token_endpoint: "http://127.0.0.1:9/t".into(), revocation_endpoint: None, client_id: "c".into(), client_secret: None, resource: String::new(), relay: None };
    s.k.keep_sign_in("google", &primary, fresh_tokens(granted(&ans).unwrap(), client)).await.unwrap();

    let rec = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    let key = FeedKey::from_descriptor("mo", "google", "primary", rec.generation, rec.subject_ref.as_deref().unwrap(), &gmail_desc(json!({ "label_ids": ["INBOX"] })));

    // Commit first page with a history_lost gap and one message.
    let p1 = ObservationPageV1 {
        feed_ref: key.binding_id(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        observed_start: "2026-12-24T12:00:00Z".into(),
        observed_finish: "2026-12-24T12:00:01Z".into(),
        changes: vec![sample_change("m1", "100", "millisecond")],
        continuation_ref: None,
        terminal_cursor_ref: Some("hist-100".into()),
        gaps: vec![CoverageGap::new("history_lost", "expired historyId", false)],
        complete: true,
        completeness_basis: "history_replay_complete".into(),
        provider_sequence: Some("100".into()),
    };
    let r1 = s.k.commit_observation_page(&key, None, "round-1", &p1, "kernel").await.unwrap().unwrap();
    assert_eq!(r1.new_changes, 1);
    assert_eq!(r1.gaps_recorded, vec!["history_lost".to_string()]);
    assert!(r1.resulting_cursor_ref.is_some());

    // Optimistic concurrency: stale expected_cursor_ref (None) must conflict.
    let stale_cur = s.k.commit_observation_page(&key, None, "round-stale", &p1, "kernel").await.unwrap();
    assert!(matches!(stale_cur, Err(SyncConflict::CursorMismatch { .. })));

    // Second page with same (m1, 100) + new (m2, 101): deduplicates m1, preserves history_lost gap.
    let p2 = ObservationPageV1 {
        changes: vec![sample_change("m1", "100", "millisecond"), sample_change("m2", "101", "millisecond")],
        terminal_cursor_ref: Some("hist-101".into()),
        gaps: vec![],
        ..p1.clone()
    };
    let r2 = s.k.commit_observation_page(&key, r1.resulting_cursor_ref.clone(), "round-2", &p2, "kernel").await.unwrap().unwrap();
    assert_eq!(r2.new_changes, 1, "duplicate (m1, 100) must be deduplicated");
    let feed = s.k.read(|st| st.observation.get(&key.binding_id()).cloned()).unwrap();
    assert!(feed.active_gaps.contains(&"history_lost".to_string()), "prior gap must survive cursor advance");

    // Disconnect invalidates the generation; further commits on old generation conflict with StaleGeneration.
    s.k.disconnect("google", &primary, "person:mo").await.unwrap();
    let stale_gen = s.k.commit_observation_page(&key, r2.resulting_cursor_ref, "round-3", &p2, "kernel").await.unwrap();
    assert!(matches!(stale_gen, Err(SyncConflict::StaleGeneration { .. })));
}

#[tokio::test]
async fn incomplete_observation_page_cancels_conditional_send_without_marking_poll_complete() {
    use crate::staging::{Change, DestinationProvenance, Plan, Resolution, StageKind, StagedItem};
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let primary = crate::connectors::AccountRef::primary("mo");
    let prep = s.k.prepare_connection_generation("gmail", &primary, "person:mo").await.unwrap();
    let id = crate::connectors::generation::extract_provider_identity(&json!({"sub": "sub_inc"}), None);
    s.k.activate_connection_generation("gmail", &primary, &prep, &id, "cred_inc", Some("mo@example.com".into()), "person:mo").await.unwrap().unwrap();
    let key = FeedKey::from_descriptor("mo", "gmail", "primary", prep.generation, &id.subject_ref, &gmail_desc(json!({ "label_ids": ["INBOX"] })));
    let now = chrono::Utc::now();
    let staged_id = "st_inc_1".to_string();
    let item = StagedItem {
        id: staged_id.clone(),
        run: "r1".into(),
        task: "t1".into(),
        person: "mo".into(),
        tool: "gmail__send_message".into(),
        app: "gmail".into(),
        app_title: Some("Gmail".into()),
        account: None,
        kind: StageKind::NativeDraft { draft_id: None },
        sentence: "Send mail".into(),
        input: json!({ "to": "jaz@example.com" }),
        shown: None,
        provenance: vec![DestinationProvenance { destination: "jaz@example.com".into(), source: "planned".into() }],
        created_at: now - chrono::Duration::minutes(5),
        resolution: None,
        grant_id: None,
        hash: Some("h1".into()),
        plan: Some(Plan {
            at: now + chrono::Duration::minutes(10),
            unless_reply: true,
            thread: Some("thr_inc".into()),
            work: None,
            approved_by: Some("person:mo".into()),
            hold: None,
            before_dispatch: false,
        }),
        revision: 1,
        condition: None,
        condition_deadline: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    };
    s.k.emit("kernel", crate::events::Ev::Staged(Change::Created(Box::new(item)))).await.unwrap();

    let mut ch = sample_change("m_inc_1", "1", "millisecond");
    ch.thread_id = Some("thr_inc".into());
    ch.from = Some("jaz@example.com".into());
    ch.subject = Some("Re: hi".into());
    let page = ObservationPageV1 {
        feed_ref: key.binding_id(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        observed_start: now.to_rfc3339(),
        observed_finish: now.to_rfc3339(),
        changes: vec![ch],
        continuation_ref: Some("next_p".into()),
        terminal_cursor_ref: None,
        gaps: vec![],
        complete: false,
        completeness_basis: "partial_page".into(),
        provider_sequence: None,
    };
    let page_news = super::ingest_tx::inbound_page_news(&page);
    let receipt = s.k.commit_observation_advance(&key, None, "r_inc", &page, "mo", "list_messages", true, None, &[], &page_news, now, "kernel").await.unwrap().unwrap();
    assert_eq!(receipt.resulting_cursor_ref, None, "incomplete page must not advance cursor");

    let resolved = s.k.read(|st| st.staged.get(&staged_id).and_then(|i| i.resolution));
    assert_eq!(resolved, Some(Resolution::Replied), "qualifying reply on incomplete page must cancel conditional plan");
    assert!(s.k.read(|st| st.watch.window("mo", "gmail", "list_messages").is_none()), "incomplete page must not advance WatchedSeen");

    // Cursor conflict must reject atomically with zero partial cancellations or delivery batches.
    let conflict =
        s.k.commit_observation_advance(&key, Some("wrong_cursor".into()), "r_bad", &page, "mo", "list_messages", false, None, &[], &page_news, now, "kernel").await.unwrap();
    assert!(matches!(conflict, Err(SyncConflict::CursorMismatch { .. })), "cursor mismatch must conflict atomically");
}

#[tokio::test]
async fn first_read_seed_evaluates_baseline_reply_and_cancels_conditional_plan() {
    use crate::staging::{Change, DestinationProvenance, Plan, Resolution, StageKind, StagedItem};

    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let now = chrono::Utc::now();
    let staged_id = "st_seed_reply".to_string();
    let item = StagedItem {
        id: staged_id.clone(),
        run: "run_seed".into(),
        task: "task_seed".into(),
        person: "mo".into(),
        tool: "gmail__send".into(),
        app: "gmail".into(),
        app_title: Some("Gmail".into()),
        account: None,
        kind: StageKind::NativeDraft { draft_id: None },
        sentence: "Send mail".into(),
        input: json!({ "to": "jaz@example.com" }),
        shown: None,
        provenance: vec![DestinationProvenance { destination: "jaz@example.com".into(), source: "planned".into() }],
        created_at: now - chrono::Duration::minutes(5),
        resolution: None,
        grant_id: None,
        hash: Some("h_seed".into()),
        plan: Some(Plan {
            at: now + chrono::Duration::minutes(10),
            unless_reply: true,
            thread: Some("thr_seed".into()),
            work: None,
            approved_by: Some("person:mo".into()),
            hold: None,
            before_dispatch: false,
        }),
        revision: 1,
        condition: None,
        condition_deadline: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    };
    s.k.emit("kernel", crate::events::Ev::Staged(Change::Created(Box::new(item)))).await.unwrap();

    let watch =
        crate::config::Watch { tool: "list_messages".into(), items: "/messages".into(), id: "message_id".into(), input: Some(json!({})), poll_minutes: Some(5), observation: None };
    let data = json!({
        "messages": [
            { "message_id": "m_seed_reply", "thread_id": "thr_seed", "from": "jaz@example.com", "subject": "Re: hi" },
            { "message_id": "m_seed_old", "thread_id": "thr_other", "from": "news@example.com", "subject": "Newsletter" }
        ]
    });
    // First read ever (window is None): must cancel the conditional plan on baseline reply
    // without flooding historical ambient items, and seed WatchedSeen in the same transaction.
    let answered = s.k.note_watched("mo", "gmail", "list_messages", &[watch], &data).await;
    assert!(!answered, "legacy first-read seed does not count as incremental change");
    assert_eq!(s.k.read(|st| st.staged.get(&staged_id).and_then(|i| i.resolution)), Some(Resolution::Replied), "first-read seed must cancel matching conditional send");
    assert!(s.k.read(|st| st.watch.window("mo", "gmail", "list_messages").is_some()), "WatchedSeen must be committed with the seed");
    assert!(s.k.read(|st| st.attention.pending_for_owner("mo").iter().all(|d| !d.is_ambient())), "seed must not emit ambient delivery links for historical items");
}

/// R16: Kernel FeedState persists `continuation_ref` across incomplete slices
/// and clears it on completion, and evicts `seen_revisions` in FIFO insertion order.
#[test]
fn r16_continuation_ref_persists_until_complete_and_fifo_seen_eviction() {
    let mut ledger = crate::observation::Ledger::default();
    let now = chrono::Utc::now();
    // Slice 1: incomplete with continuation_ref -> cursor stays None, continuation_ref stored.
    ledger.apply(
        &crate::events::FeedAdvancedPayload {
            v: 1,
            owner: "mo".into(),
            connector: "google".into(),
            slot: "primary".into(),
            source_id: "gmail_inbox".into(),
            binding_id: "feed_r16".into(),
            connection_generation: 1,
            definition_revision: "d1".into(),
            expected_cursor_ref: None,
            resulting_cursor_ref: None,
            round_id: "obs_1".into(),
            observed_start: now,
            observed_finish: now,
            complete: false,
            gaps: vec![],
            change_count: 2,
            provider_sequence: None,
            strict_absence_ok: Some(false),
            completeness_basis: Some("incomplete".into()),
            cursor_secret: None,
            continuation_ref: Some("seed:900:p65".into()),
            changes: vec![json!({ "object_id": "zzz_first", "revision": "1" }), json!({ "object_id": "aaa_second", "revision": "1" })],
        },
        now,
        1,
    );
    let st1 = ledger.get("feed_r16").unwrap();
    assert_eq!(st1.continuation_ref.as_deref(), Some("seed:900:p65"));
    assert!(st1.cursor_ref.is_none());

    // Slice 2: complete -> continuation_ref cleared, terminal cursor committed.
    ledger.apply(
        &crate::events::FeedAdvancedPayload {
            v: 1,
            owner: "mo".into(),
            connector: "google".into(),
            slot: "primary".into(),
            source_id: "gmail_inbox".into(),
            binding_id: "feed_r16".into(),
            connection_generation: 1,
            definition_revision: "d1".into(),
            expected_cursor_ref: None,
            resulting_cursor_ref: Some("cur_final".into()),
            round_id: "obs_1".into(),
            observed_start: now,
            observed_finish: now,
            complete: true,
            gaps: vec![],
            change_count: 4095,
            provider_sequence: Some("905".into()),
            strict_absence_ok: Some(true),
            completeness_basis: Some("history_replay_complete".into()),
            cursor_secret: Some("905".into()),
            continuation_ref: None,
            changes: (0..4095).map(|i| json!({ "object_id": format!("m_{i:04}"), "revision": "1" })).collect(),
        },
        now,
        2,
    );
    let st2 = ledger.get("feed_r16").unwrap();
    assert!(st2.continuation_ref.is_none(), "completed slice must clear continuation_ref");
    assert_eq!(st2.cursor_ref.as_deref(), Some("cur_final"));
    // 2 + 4095 = 4097 inserted; cap is 4096 -> oldest inserted ("zzz_first") evicted, NOT lexicographically smallest ("aaa_second")!
    assert!(!ledger.has_seen_revision("feed_r16", "zzz_first", "1"), "FIFO eviction must drop oldest inserted key");
    assert!(ledger.has_seen_revision("feed_r16", "aaa_second", "1"), "newer lexicographically smaller key must be retained");
}

/// Regression: committing a watch read must not emit a second `WatchPolled` at
/// finish time, otherwise `last_polled` jumps forward and swallows push hints
/// that arrived while the read was in flight.
#[tokio::test]
async fn commit_watch_matches_preserves_poll_start_timestamp() {
    let s = server_with("", |_| axum::Router::new()).await;
    s.k.emit("person:mo", crate::events::Ev::WatchPolled { person: "mo".into(), app: "gmail".into(), tool: "list_messages".into() }).await.unwrap();
    let poll_start = s.k.read(|st| st.watch.last_polled("mo", "gmail", "list_messages")).expect("WatchPolled sets last_polled");

    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    s.k.commit_watch_matches_atomic("mo", "gmail", "list_messages", vec!["m1".into()], &[], &[], true, poll_start).await.unwrap();

    let recorded = s.k.read(|st| st.watch.last_polled("mo", "gmail", "list_messages"));
    assert_eq!(recorded, Some(poll_start), "watch commit must not advance last_polled past poll start");
}

/// Blocker 2 regression: `cursor_secret` and `continuation_ref` are stripped into
/// owner-scoped `public.content` on write; `recall_feed_tokens` must restore them
/// from `public.content` when absent from in-memory `FeedState` after a restart.
#[tokio::test]
async fn stripped_feed_tokens_are_recalled_from_owner_content_after_restart() {
    let s = server_with(CFG, |_| axum::Router::new()).await;
    let primary = AccountRef::primary("mo");
    let head = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"iss":"https://accounts.google.com","sub":"sub-restart","email":"mo@work.com"}"#);
    let ans = json!({ "access_token": "tok", "refresh_token": "rt", "expires_in": 3600, "id_token": format!("{head}.{claims}.") });
    let client =
        Client { token_endpoint: "http://127.0.0.1:9/t".into(), revocation_endpoint: None, client_id: "c".into(), client_secret: None, resource: String::new(), relay: None };
    s.k.keep_sign_in("google", &primary, fresh_tokens(granted(&ans).unwrap(), client)).await.unwrap();
    let rec = s.k.read(|st| st.connections.get("mo", "google", "primary").cloned()).unwrap();
    let key = FeedKey::from_descriptor("mo", "google", "primary", rec.generation, rec.subject_ref.as_deref().unwrap(), &gmail_desc(json!({ "label_ids": ["INBOX"] })));
    let binding_id = key.binding_id();

    // 1) Incomplete slice commits continuation_ref -> simulate stripped restart by replaying stripped events into state.
    let partial = ObservationPageV1 {
        feed_ref: binding_id.clone(),
        adapter_kind: ADAPTER_GMAIL_HISTORY_V1.into(),
        observed_start: "2026-12-24T12:00:00Z".into(),
        observed_finish: "2026-12-24T12:00:01Z".into(),
        changes: vec![sample_change("m_p1", "10", "millisecond")],
        continuation_ref: Some("seed:500:p65".into()),
        terminal_cursor_ref: None,
        gaps: vec![],
        complete: false,
        completeness_basis: "partial_slice".into(),
        provider_sequence: None,
    };
    s.k.commit_observation_page(&key, None, "r_p1", &partial, "kernel").await.unwrap().unwrap();
    // Replay ONLY the stripped event into a brand-new Ledger (exactly as restart does)
    // and assert recall_feed_tokens_for restores continuation_ref from owner content.
    let raw_events = s.k.log.load().await.unwrap();
    let ev1 = raw_events.iter().rev().find(|e| matches!(e.ev, crate::events::Ev::FeedAdvanced(_))).unwrap();
    let (stripped_val, _) = crate::log::split(serde_json::to_value(&ev1.ev).unwrap());
    let crate::events::Ev::FeedAdvanced(p1_stripped) = serde_json::from_value(stripped_val).unwrap() else { unreachable!() };
    assert!(p1_stripped.continuation_ref.is_none(), "content::split strips continuation_ref");
    let mut replayed = Ledger::default();
    replayed.apply(&p1_stripped, ev1.at, ev1.seq);
    let f1 = replayed.get(&binding_id).unwrap();
    assert!(f1.continuation_ref.is_none(), "replayed state has no inline continuation_ref");
    let (_, _, recalled_cont) = s.k.recall_feed_tokens_for("mo", f1).await;
    assert_eq!(recalled_cont.as_deref(), Some("seed:500:p65"));

    // 2) Complete slice commits cursor_secret -> replay stripped event into fresh Ledger and recall cursor_secret.
    let complete = ObservationPageV1 {
        changes: vec![sample_change("m_p2", "11", "millisecond")],
        continuation_ref: None,
        terminal_cursor_ref: Some("hist-905".into()),
        complete: true,
        completeness_basis: "history_replay_complete".into(),
        ..partial
    };
    s.k.commit_observation_page(&key, None, "r_p2", &complete, "kernel").await.unwrap().unwrap();
    let raw_events2 = s.k.log.load().await.unwrap();
    let ev2 = raw_events2.iter().rev().find(|e| matches!(e.ev, crate::events::Ev::FeedAdvanced(_))).unwrap();
    let (stripped_val2, _) = crate::log::split(serde_json::to_value(&ev2.ev).unwrap());
    let crate::events::Ev::FeedAdvanced(p2_stripped) = serde_json::from_value(stripped_val2).unwrap() else { unreachable!() };
    assert!(p2_stripped.cursor_secret.is_none(), "content::split strips cursor_secret");
    replayed.apply(&p2_stripped, ev2.at, ev2.seq);
    let f2 = replayed.get(&binding_id).unwrap();
    assert!(f2.cursor_secret.is_none(), "replayed state has no inline cursor_secret");
    let (cur_ref, cur_secret, cont_after) = s.k.recall_feed_tokens_for("mo", f2).await;
    assert!(cur_ref.is_some());
    assert_eq!(cur_secret.as_deref(), Some("hist-905"));
    assert!(cont_after.is_none(), "completed slice clears continuation_ref");
}
