//! Phase 2 unit tests: blast-radius standing mandates, delayed undo grace-window
//! dispatch/cancel/revocation, and evidence-backed trust graduation streaks.

use super::grace::{grace_view, GraceCommandBody, GraceCommandResult, GraceOp};
use super::streaks::{graduation_hint_for, TRUST_STREAK_THRESHOLD};
use super::{Change, DestinationProvenance, Resolution, StageKind, StagedItem};
use crate::events::Ev;
use crate::rules::{compile, extract_financial_usd, Effect};
use chrono::{Duration, Utc};
use serde_json::json;

fn staged_mail(id: &str, person: &str, to: &str) -> StagedItem {
    StagedItem {
        id: id.into(),
        run: "r1".into(),
        task: "t1".into(),
        person: person.into(),
        tool: "gmail__send".into(),
        app: "gmail".into(),
        app_title: Some("Gmail".into()),
        account: None,
        kind: StageKind::NativeDraft { draft_id: None },
        sentence: format!("Send email to {to}"),
        input: json!({ "to": [to], "subject": "Update", "body": "Ready." }),
        shown: None,
        provenance: vec![DestinationProvenance { destination: to.into(), source: "test".into() }],
        created_at: Utc::now(),
        resolution: None,
        grant_id: None,
        hash: Some("h1".into()),
        plan: None,
        revision: 0,
        condition: None,
        condition_deadline: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    }
}

#[test]
fn blast_radius_rule_expiration_and_financial_extraction() {
    let now = Utc::now();
    let mut compiled = compile("alice", "stripe", "stripe__refund", &["customer@acme.example".into()], false, Effect::Allow).unwrap();
    compiled.max_financial_usd = Some(50.0);
    compiled.grace_window_secs = Some(300);
    compiled.tier = Some(2);
    compiled.expires_at = Some(now + Duration::hours(1));

    let mut ledger = crate::rules::Ledger::default();
    ledger.apply(&crate::rules::Change::Proposed { id: "r1".into(), person: "alice".into(), compiled: Some(compiled), words: None });
    ledger.apply(&crate::rules::Change::Accepted { id: "r1".into() });
    assert!(ledger.get("r1").unwrap().live_at(now));
    assert!(!ledger.get("r1").unwrap().live_at(now + Duration::hours(2)), "expired rule must not remain live");

    assert_eq!(extract_financial_usd(&json!({ "amount_usd": 42.5 })), Some(42.5));
    assert_eq!(extract_financial_usd(&json!({ "amount_cents": 2500, "currency": "USD" })), Some(25.0));
    assert_eq!(extract_financial_usd(&json!({ "amount": 100.0, "currency": "EUR" })), None);
    assert_eq!(extract_financial_usd(&json!({ "amount_usd": -5.0 })), None);
}

#[test]
fn trust_streaks_graduate_after_three_unedited_sends_and_reset_on_edit() {
    let mut state = crate::state::State::default();
    for idx in 0..TRUST_STREAK_THRESHOLD {
        let id = format!("st_{idx}");
        state.staged.apply(&Change::Created(Box::new(staged_mail(&id, "alice", "finance@acme.example"))));
        state.staged.apply(&Change::Resolved { id, outcome: Resolution::Sent, by: "person:alice".into(), grant_id: None });
    }
    let next = staged_mail("st_next", "alice", "finance@acme.example");
    state.staged.apply(&Change::Created(Box::new(next.clone())));
    let hint = graduation_hint_for(&state, &next).expect("3 consecutive unedited sends must surface a graduation hint");
    assert_eq!(hint["streak"], TRUST_STREAK_THRESHOLD);
    assert_eq!(hint["scope"], "domain");
    assert_eq!(hint["destination"], "@acme.example");

    // Editing once resets the streak to zero.
    state.staged.apply(&Change::Resolved { id: "st_next".into(), outcome: Resolution::Edited, by: "person:alice".into(), grant_id: None });
    let after_edit = staged_mail("st_after", "alice", "finance@acme.example");
    state.staged.apply(&Change::Created(Box::new(after_edit.clone())));
    assert!(graduation_hint_for(&state, &after_edit).is_none(), "edited send must reset the graduation streak");
}

#[tokio::test(flavor = "multi_thread")]
async fn grace_window_cancel_is_idempotent_and_revoked_mandate_blocks_dispatch() {
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let now = Utc::now();
    let mut compiled = compile("mo", "gmail", "gmail__send", &["bob@acme.example".into()], false, Effect::Allow).unwrap();
    compiled.grace_window_secs = Some(300);
    compiled.tier = Some(2);
    s.k.emit("person:mo", Ev::Rule(crate::rules::Change::Proposed { id: "rule_g1".into(), person: "mo".into(), compiled: Some(compiled), words: None })).await.unwrap();
    s.k.emit("person:mo", Ev::Rule(crate::rules::Change::Accepted { id: "rule_g1".into() })).await.unwrap();

    // 1. Cancel during grace window via checked command (idempotent replay + stale revision check).
    let item1 = staged_mail("st_g1", "mo", "bob@acme.example");
    s.k.emit_all(vec![
        ("kernel", Ev::Staged(Change::Created(Box::new(item1)))),
        (
            "kernel",
            Ev::Staged(Change::EffectReserved {
                id: "st_g1".into(),
                reservation_id: "resv_g1".into(),
                operation_id: "op_g1".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: now,
                unconditional: true,
                dispatch_at: Some(now + Duration::seconds(300)),
                mandate_rule_id: Some("rule_g1".into()),
            }),
        ),
    ])
    .await
    .unwrap();

    let view = s.k.read(|st| st.staged.get("st_g1").and_then(|i| grace_view(st, i))).expect("pending grace view");
    assert_eq!(view["state"], "pending_grace");

    // Legacy POST /v1/staged/{id} route must conflict while grace window is active.
    let legacy = s.k.resolve_staged_checked("st_g1", Resolution::Sent, "person:mo", None, None).await.unwrap();
    assert!(matches!(legacy, super::routes::ResolveOutcome::Conflict(_)), "legacy staged route must reject active grace reservation");

    // Stale revision conflicts.
    let stale =
        s.k.handle_grace_command("st_g1", "mo", GraceCommandBody { command_id: "cmd_stale".into(), expected_revision: 0, operation: GraceOp::Cancel, edited_input: None })
            .await
            .unwrap();
    assert!(matches!(stale, GraceCommandResult::Conflict(_)));

    // Valid cancel succeeds and replays idempotently.
    let ok1 =
        s.k.handle_grace_command("st_g1", "mo", GraceCommandBody { command_id: "cmd_cancel_1".into(), expected_revision: 1, operation: GraceOp::Cancel, edited_input: None })
            .await
            .unwrap();
    let v1 = match ok1 {
        GraceCommandResult::Ok(v) => v,
        GraceCommandResult::Conflict(v) => panic!("expected Ok, got conflict: {v}"),
    };
    assert_eq!(v1["cancelled"], true);
    assert_eq!(v1["outcome"], "discarded");

    let replay =
        s.k.handle_grace_command("st_g1", "mo", GraceCommandBody { command_id: "cmd_cancel_1".into(), expected_revision: 1, operation: GraceOp::Cancel, edited_input: None })
            .await
            .unwrap();
    assert!(matches!(replay, GraceCommandResult::Ok(v) if v == v1));

    // 2. GraceOp::Edit cancels active grace reservation and creates a fresh plain restaged item.
    let item_edit = staged_mail("st_edit", "mo", "carol@acme.example");
    s.k.emit_all(vec![
        ("kernel", Ev::Staged(Change::Created(Box::new(item_edit)))),
        (
            "kernel",
            Ev::Staged(Change::EffectReserved {
                id: "st_edit".into(),
                reservation_id: "resv_edit".into(),
                operation_id: "op_edit".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: now,
                unconditional: true,
                dispatch_at: Some(now + Duration::seconds(180)),
                mandate_rule_id: Some("rule_g1".into()),
            }),
        ),
    ])
    .await
    .unwrap();
    let edit_res =
        s.k.handle_grace_command(
            "st_edit",
            "mo",
            GraceCommandBody { command_id: "cmd_edit_1".into(), expected_revision: 1, operation: GraceOp::Edit, edited_input: Some(json!({ "body": "Updated during grace" })) },
        )
        .await
        .unwrap();
    let edit_v = match edit_res {
        GraceCommandResult::Ok(v) => v,
        GraceCommandResult::Conflict(v) => panic!("expected edit Ok, got {v}"),
    };
    let restaged_id = edit_v["restaged_id"].as_str().expect("restaged_id must be returned");
    let restaged = s.k.read(|st| st.staged.get(restaged_id).cloned()).expect("restaged item exists");
    assert_eq!(restaged.input["body"], "Updated during grace");
    assert!(restaged.reservation.is_none(), "edited item must require fresh review without auto-dispatch");

    // 3. Unattended kernel:grace auto-sends must NOT increment human approval streaks.
    let item_auto = staged_mail("st_auto", "mo", "auto@acme.example");
    s.k.emit_all(vec![
        ("kernel", Ev::Staged(Change::Created(Box::new(item_auto)))),
        ("kernel", Ev::Staged(Change::Resolved { id: "st_auto".into(), outcome: Resolution::Sent, by: "kernel:grace".into(), grant_id: Some("rule_g1".into()) })),
    ])
    .await
    .unwrap();
    assert_eq!(s.k.read(|st| st.staged.streaks.streak("mo", "gmail", "gmail__send", "auto@acme.example")), 0);

    // 4. Revoking the standing mandate before dispatch_at prevents dispatch when dispatch_grace_due runs.
    let item2 = staged_mail("st_g2", "mo", "bob@acme.example");
    s.k.emit_all(vec![
        ("kernel", Ev::Staged(Change::Created(Box::new(item2)))),
        (
            "kernel",
            Ev::Staged(Change::EffectReserved {
                id: "st_g2".into(),
                reservation_id: "resv_g2".into(),
                operation_id: "op_g2".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: now - Duration::seconds(60),
                unconditional: true,
                dispatch_at: Some(now - Duration::seconds(1)),
                mandate_rule_id: Some("rule_g1".into()),
            }),
        ),
    ])
    .await
    .unwrap();
    s.k.emit("person:mo", Ev::Rule(crate::rules::Change::Removed { id: "rule_g1".into() })).await.unwrap();

    s.k.dispatch_grace_due(now).await;
    let st2 = s.k.read(|st| st.staged.get("st_g2").cloned()).unwrap();
    assert_eq!(st2.resolution, Some(Resolution::Discarded), "revoked mandate must cancel grace item instead of sending");
    assert_eq!(st2.reservation.as_ref().and_then(|r| r.cancel_reason.as_deref()), Some("mandate_narrowed_or_revoked"));

    s.done().await;
}
