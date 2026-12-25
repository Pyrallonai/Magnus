use super::*;
use crate::admin_app::tests::server_with;
use crate::events::Ev;
use crate::staging::condition_routes::{condition_view, ConditionCommandResult};
use crate::staging::plan::Plan;
use crate::staging::send::Claim;
use crate::staging::{Change, Resolution, StageKind, StagedItem};
use chrono::{Duration, Utc};
use serde_json::json;

fn bound_source(adapter_kind: &str) -> BoundSource {
    BoundSource {
        connector: "google".into(),
        slot: "primary".into(),
        connection_generation: 3,
        subject_ref: "subj_abc".into(),
        source_id: "gmail_inbox".into(),
        binding_id: "bind_1".into(),
        selector_revision: 1,
        adapter_kind: adapter_kind.into(),
        advertised_predicates: vec!["discovery".into(), "positive_reply".into(), "strict_negative_absence".into()],
    }
}

fn reply_condition(cutoff: CutoffRule, adapter_kind: &str) -> ReplyConditionV1 {
    ReplyConditionV1 {
        staged_id: "st1".into(),
        approval_revision: 1,
        owner: "mo".into(),
        bound_sources: vec![bound_source(adapter_kind)],
        start_at: Utc::now() - Duration::minutes(30),
        cutoff,
        time_zone: "UTC".into(),
        thread: Some("thr_1".into()),
        participants: vec!["jaz@example.com".into()],
        expected_direction: "inbound".into(),
        linked_wait_generations: vec![],
        payload_digest: "sha256:pay".into(),
        destination_digest: "sha256:dest".into(),
    }
}

fn clean_obs(read_start: DateTime<Utc>) -> SourceObservation {
    SourceObservation {
        binding_id: "bind_1".into(),
        connection_active: true,
        connection_pending: false,
        connection_generation: Some(3),
        has_active_grant: true,
        active_gaps: vec![],
        last_read_start: Some(read_start),
        last_read_finish: Some(read_start + Duration::seconds(2)),
        cursor_ref: Some("cur_9999999999999999".into()),
        matching_high_water_seq: 42,
        latest_page_strict_ok: true,
    }
}

#[test]
fn positive_reply_wins_even_when_other_source_is_missing_or_revoked() {
    let now = Utc::now();
    let cutoff = now - Duration::minutes(5);
    let cond = reply_condition(CutoffRule::FixedAt { at: cutoff }, "gmail_history_v1");
    let snap = ConditionSnapshot {
        positive_reply: Some(PositiveReply { source_ref: "msg_42".into(), at: cutoff - Duration::minutes(1) }),
        sources: vec![],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: true,
        matching_pending: true,
        remote_conditional_send_supported: false,
    };
    assert_eq!(evaluate(&cond, &snap, now), ConditionDecision::Replied { source_ref: "msg_42".into(), at: cutoff - Duration::minutes(1) });
}

#[test]
fn uncertified_mail_connectors_never_satisfy_strict_negative_absence() {
    let now = Utc::now();
    let cutoff = now - Duration::minutes(5);
    for adapter in ["gmail_history_v1", "graph_messages_delta_v1"] {
        let cond = reply_condition(CutoffRule::FixedAt { at: cutoff }, adapter);
        let snap = ConditionSnapshot {
            positive_reply: None,
            sources: vec![clean_obs(cutoff + Duration::seconds(10))],
            deadline_at: cutoff + Duration::minutes(60),
            expired_authority: false,
            matching_pending: false,
            remote_conditional_send_supported: false,
        };
        assert_eq!(evaluate(&cond, &snap, now), ConditionDecision::Unknown { reason: UnknownReason::UnsupportedPredicate, retry_at: None });
    }
}

#[test]
fn synthetic_negative_control_validates_kernel_proof_rules() {
    let now = Utc::now();
    let cutoff = now - Duration::minutes(5);
    let cond = reply_condition(CutoffRule::FixedAt { at: cutoff }, "synthetic_strict_v1");

    // 1. Read started BEFORE cutoff must NOT satisfy even if it finished after cutoff.
    let mut pre_cutoff = clean_obs(cutoff - Duration::seconds(5));
    pre_cutoff.last_read_finish = Some(cutoff + Duration::seconds(5));
    let snap_early = ConditionSnapshot {
        positive_reply: None,
        sources: vec![pre_cutoff],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: false,
        matching_pending: false,
        remote_conditional_send_supported: false,
    };
    assert!(matches!(evaluate(&cond, &snap_early, now), ConditionDecision::Unknown { reason: UnknownReason::UnverifiableCutoff, retry_at: Some(_) }));

    // 2. Stale connection generation is rejected.
    let mut stale = clean_obs(cutoff + Duration::seconds(10));
    stale.connection_generation = Some(4);
    let snap_stale = ConditionSnapshot {
        positive_reply: None,
        sources: vec![stale],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: false,
        matching_pending: false,
        remote_conditional_send_supported: false,
    };
    assert_eq!(evaluate(&cond, &snap_stale, now), ConditionDecision::Unknown { reason: UnknownReason::StaleGeneration, retry_at: None });

    // 3. History gap blocks absence proof.
    let mut gapped = clean_obs(cutoff + Duration::seconds(10));
    gapped.active_gaps = vec!["history_lost".into()];
    let snap_gap = ConditionSnapshot {
        positive_reply: None,
        sources: vec![gapped],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: false,
        matching_pending: false,
        remote_conditional_send_supported: false,
    };
    assert_eq!(evaluate(&cond, &snap_gap, now), ConditionDecision::Unknown { reason: UnknownReason::HistoryLost, retry_at: None });

    // 4. BeforeDispatch without remote conditional op never weakens to local locking.
    let before_dispatch = reply_condition(CutoffRule::BeforeDispatch, "synthetic_strict_v1");
    let snap_ok = ConditionSnapshot {
        positive_reply: None,
        sources: vec![clean_obs(cutoff + Duration::seconds(10))],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: false,
        matching_pending: false,
        remote_conditional_send_supported: false,
    };
    assert_eq!(evaluate(&before_dispatch, &snap_ok, now), ConditionDecision::Unknown { reason: UnknownReason::UnsupportedPredicate, retry_at: None });

    // 5. All properties satisfied -> Satisfied(proof).
    match evaluate(&cond, &snap_ok, now) {
        ConditionDecision::Satisfied(proofs) => {
            assert_eq!(proofs.len(), 1);
            assert_eq!(proofs[0].binding_id, "bind_1");
            assert_eq!(proofs[0].matching_high_water_seq, 42);
            assert!(proofs[0].page_complete);
        }
        other => panic!("expected Satisfied, got {other:?}"),
    }
}

async fn stage_conditional_item(k: &crate::kernel::Kernel, at: DateTime<Utc>) -> String {
    let id = crate::kernel::new_id("st_cond");
    let item = StagedItem {
        id: id.clone(),
        run: "r1".into(),
        task: "t1".into(),
        person: "mo".into(),
        tool: "gmail__send_message".into(),
        app: "gmail".into(),
        app_title: Some("Gmail".into()),
        account: Some("mo@example.com".into()),
        kind: StageKind::NativeDraft { draft_id: None },
        sentence: "Send mail to jaz@example.com".into(),
        input: json!({ "to": "jaz@example.com", "subject": "Follow up" }),
        shown: None,
        provenance: vec![crate::staging::DestinationProvenance { destination: "jaz@example.com".into(), source: "planned".into() }],
        created_at: Utc::now() - Duration::minutes(10),
        resolution: None,
        grant_id: None,
        hash: Some("h_cond_1".into()),
        plan: Some(Plan { at, unless_reply: true, thread: Some("thr_1".into()), work: Some("w1".into()), approved_by: None, hold: None }),
        revision: 0,
        condition: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    };
    k.emit("kernel", Ev::Staged(Change::Created(Box::new(item)))).await.expect("stage");
    id
}

#[tokio::test]
async fn condition_commands_enforce_idempotency_revision_and_renewal_window() {
    let due = Utc::now() - Duration::minutes(90);
    let srv = server_with("", |_| axum::Router::new()).await;
    let id = stage_conditional_item(&srv.k, due).await;

    let res = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-approve-1".into(), expected_revision: 0, operation: ConditionOp::Approve })
        .await
        .expect("approve");
    let first_receipt = match res {
        ConditionCommandResult::Ok(v) => v,
        ConditionCommandResult::Conflict(v) => panic!("unexpected conflict: {v}"),
    };
    assert_eq!(first_receipt["revision"], 1);
    assert_eq!(first_receipt["approved"], true);

    let replay = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-approve-1".into(), expected_revision: 0, operation: ConditionOp::Approve })
        .await
        .expect("replay");
    match replay {
        ConditionCommandResult::Ok(v) => assert_eq!(v, first_receipt),
        ConditionCommandResult::Conflict(v) => panic!("expected replay, got conflict: {v}"),
    }

    let reused = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-approve-1".into(), expected_revision: 0, operation: ConditionOp::Cancel })
        .await
        .expect("reused");
    assert!(matches!(reused, ConditionCommandResult::Conflict(_)));

    let stale = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-cancel-stale".into(), expected_revision: 0, operation: ConditionOp::Cancel })
        .await
        .expect("stale");
    assert!(matches!(stale, ConditionCommandResult::Conflict(_)));

    srv.k
        .emit("kernel", Ev::Staged(Change::Held { id: id.clone(), reason: "unsupported_predicate".into(), held_at: Utc::now(), deadline_at: due + Duration::minutes(60) }))
        .await
        .expect("hold");
    let held_view = srv.k.read(|s| condition_view(s, s.staged.get(&id).expect("item"))).expect("view");
    assert_eq!(held_view["state"], "held");
    assert_eq!(held_view["hold_reason"], "unsupported_predicate");

    let renew_rev = srv.k.read(|s| s.staged.get(&id).expect("item").revision);
    let renewed = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-renew-1".into(), expected_revision: renew_rev, operation: ConditionOp::RenewVerification })
        .await
        .expect("renew");
    let r_val = match renewed {
        ConditionCommandResult::Ok(v) => v,
        ConditionCommandResult::Conflict(v) => panic!("unexpected renew conflict: {v}"),
    };
    assert_eq!(r_val["held"], false);
    let new_view = srv.k.read(|s| condition_view(s, s.staged.get(&id).expect("item"))).expect("view");
    assert_eq!(new_view["state"], "approved_waiting");
}

#[tokio::test]
async fn authorize_unconditional_blocks_during_unresolved_dispatch() {
    let due = Utc::now() + Duration::minutes(30);
    let srv = server_with("", |_| axum::Router::new()).await;
    let id = stage_conditional_item(&srv.k, due).await;
    srv.k
        .emit(
            "person:mo",
            Ev::Staged(Change::EffectReserved {
                id: id.clone(),
                reservation_id: "resv_1".into(),
                operation_id: "op_1".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: Utc::now(),
                unconditional: false,
            }),
        )
        .await
        .expect("reserve");
    srv.k
        .emit(
            "kernel",
            Ev::Staged(Change::DispatchAttempted {
                id: id.clone(),
                reservation_id: "resv_1".into(),
                operation_id: "op_1".into(),
                attempt_generation: 1,
                intent_key: "ik_in_flight".into(),
                at: Utc::now(),
            }),
        )
        .await
        .expect("attempt");

    let rev = srv.k.read(|s| s.staged.get(&id).expect("item").revision);
    let blocked = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-uncond-1".into(), expected_revision: rev, operation: ConditionOp::AuthorizeUnconditional })
        .await
        .expect("blocked");
    assert!(matches!(blocked, ConditionCommandResult::Conflict(_)), "must block while dispatch is unresolved");

    let cancelled = srv
        .k
        .handle_condition_command(&id, "mo", ConditionCommandBody { command_id: "cmd-cancel-1".into(), expected_revision: rev, operation: ConditionOp::Cancel })
        .await
        .expect("cancel");
    match cancelled {
        ConditionCommandResult::Ok(v) => assert_eq!(v["reconciliation_required"], true),
        ConditionCommandResult::Conflict(v) => panic!("expected cancel reconciliation receipt, got {v}"),
    }
}

#[tokio::test]
async fn qualifying_reply_cancels_active_reservation_even_when_claim_is_busy() {
    let due = Utc::now() + Duration::minutes(30);
    let srv = server_with("", |_| axum::Router::new()).await;
    let id = stage_conditional_item(&srv.k, due).await;
    srv.k
        .emit(
            "person:mo",
            Ev::Staged(Change::EffectReserved {
                id: id.clone(),
                reservation_id: "resv_live".into(),
                operation_id: "op_live".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: Utc::now(),
                unconditional: false,
            }),
        )
        .await
        .expect("reserve");
    assert!(srv.k.read(|s| s.staged.has_active_reservation(&id, "resv_live", "op_live", 1)));

    let _busy = Claim::take(&id).expect("claim");
    let news = vec![("msg_reply_1".to_string(), json!({ "thread_id": "thr_1", "from": "jaz@example.com" }))];
    let woke = srv.k.plans_replied("mo", "gmail", &news, &[], Some(Utc::now())).await.expect("plans_replied must not bail when Claim is busy");
    assert_eq!(woke, vec![("w1".to_string(), "msg_reply_1".to_string())]);

    assert!(!srv.k.read(|s| s.staged.has_active_reservation(&id, "resv_live", "op_live", 1)));
    let item = srv.k.read(|s| s.staged.get(&id).cloned()).expect("item");
    assert_eq!(item.resolution, Some(Resolution::Replied));
    assert!(item.reservation.as_ref().is_some_and(|r| r.cancelled));
}
