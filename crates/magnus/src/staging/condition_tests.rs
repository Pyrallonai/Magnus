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
fn certified_gmail_satisfies_strict_absence_while_eventual_graph_stays_uncertified() {
    let now = Utc::now();
    let cutoff = now - Duration::minutes(5);
    let gmail_cond = reply_condition(CutoffRule::FixedAt { at: cutoff }, "gmail_history_v1");
    let snap = ConditionSnapshot {
        positive_reply: None,
        sources: vec![clean_obs(cutoff + Duration::seconds(10))],
        deadline_at: cutoff + Duration::minutes(60),
        expired_authority: false,
        matching_pending: false,
        remote_conditional_send_supported: false,
    };
    assert!(matches!(evaluate(&gmail_cond, &snap, now), ConditionDecision::Satisfied(_)), "clean certified gmail_history_v1 must satisfy strict negative absence");

    let graph_cond = reply_condition(CutoffRule::FixedAt { at: cutoff }, "graph_messages_delta_v1");
    assert_eq!(evaluate(&graph_cond, &snap, now), ConditionDecision::Unknown { reason: UnknownReason::UnsupportedPredicate, retry_at: None });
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
        plan: Some(Plan { at, unless_reply: true, thread: Some("thr_1".into()), work: Some("w1".into()), approved_by: None, hold: None, before_dispatch: false }),
        revision: 0,
        condition: None,
        condition_deadline: None,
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
                dispatch_at: None,
                mandate_rule_id: None,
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
                dispatch_at: None,
                mandate_rule_id: None,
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

#[tokio::test]
async fn verify_dispatch_fence_rejects_stale_generation_and_active_gaps_and_persists_renewed_deadline() {
    let due = Utc::now() - Duration::minutes(90);
    let srv = server_with("", |_| axum::Router::new()).await;
    let id = stage_conditional_item(&srv.k, due).await;

    // Seed an active connection generation 1 and a clean observation feed.
    let binding_id = "feed_gmail_1".to_string();
    srv.k
        .emit(
            "kernel",
            Ev::ConnectionChanged(crate::events::ConnectionChangedPayload {
                v: 1,
                owner: "mo".into(),
                connector: "gmail".into(),
                slot: "primary".into(),
                generation: 1,
                lifecycle: crate::events::ConnectionLifecycle::Active,
                subject_ref: Some("sub_mo".into()),
                credential_version: Some("cred_1".into()),
                grant_revision: 1,
                selector_revision: 1,
                subject_inherited_ok: true,
                default_slot: Some("primary".into()),
                account_label: Some("mo@example.com".into()),
                provider_subject: None,
            }),
        )
        .await
        .expect("conn");
    srv.k
        .emit(
            "kernel",
            Ev::FeedAdvanced(crate::events::FeedAdvancedPayload {
                v: 1,
                owner: "mo".into(),
                connector: "gmail".into(),
                slot: "primary".into(),
                source_id: "gmail_inbox".into(),
                binding_id: binding_id.clone(),
                connection_generation: 1,
                definition_revision: "v1".into(),
                expected_cursor_ref: None,
                resulting_cursor_ref: Some("cur_1".into()),
                round_id: "r1".into(),
                observed_start: Utc::now(),
                observed_finish: Utc::now(),
                complete: true,
                gaps: vec![],
                change_count: 0,
                provider_sequence: None,
                strict_absence_ok: Some(true),
                completeness_basis: Some("history_replay_complete".into()),
                cursor_secret: None,
                continuation_ref: None,
                changes: vec![],
            }),
        )
        .await
        .expect("feed");

    let cond = ReplyConditionV1 {
        staged_id: id.clone(),
        approval_revision: 1,
        owner: "mo".into(),
        bound_sources: vec![BoundSource {
            connector: "gmail".into(),
            slot: "primary".into(),
            connection_generation: 1,
            subject_ref: "sub_mo".into(),
            source_id: "gmail_inbox".into(),
            binding_id: binding_id.clone(),
            selector_revision: 1,
            adapter_kind: "gmail_history_v1".into(),
            advertised_predicates: vec!["strict_negative_absence".into()],
        }],
        start_at: due - Duration::hours(1),
        cutoff: CutoffRule::FixedAt { at: due },
        time_zone: "UTC".into(),
        thread: Some("thr_1".into()),
        participants: vec!["jaz@example.com".into()],
        expected_direction: "inbound".into(),
        linked_wait_generations: vec![],
        payload_digest: "h_cond_1".into(),
        destination_digest: "dest_1".into(),
    };
    let renewed_deadline = Utc::now() + Duration::minutes(60);
    srv.k
        .emit_all(vec![
            ("kernel", Ev::Staged(Change::ConditionBound { id: id.clone(), revision: 1, condition: Box::new(cond), deadline_at: due + Duration::minutes(60) })),
            ("person:mo", Ev::Staged(Change::ConditionRenewed { id: id.clone(), revision: 2, by: "person:mo".into(), deadline_at: renewed_deadline, renewed_at: Utc::now() })),
            (
                "kernel",
                Ev::Staged(Change::EffectReserved {
                    id: id.clone(),
                    reservation_id: "resv_f1".into(),
                    operation_id: "op_f1".into(),
                    generation: 1,
                    approval_revision: 2,
                    by: "person:mo".into(),
                    reserved_at: Utc::now(),
                    unconditional: false,
                    dispatch_at: None,
                    mandate_rule_id: None,
                }),
            ),
        ])
        .await
        .expect("bind & reserve");

    assert_eq!(srv.k.read(|s| s.staged.get(&id).and_then(|i| i.condition_deadline)), Some(renewed_deadline));
    let binding = crate::boundary::DispatchBinding::new(id.clone(), "resv_f1".into(), "op_f1".into(), 1);
    assert!(srv.k.read(|s| crate::staging::verify_dispatch_fence(s, &binding)).is_ok());

    // Advancing connection generation invalidates the conditional dispatch fence immediately.
    srv.k
        .emit(
            "kernel",
            Ev::ConnectionChanged(crate::events::ConnectionChangedPayload {
                v: 1,
                owner: "mo".into(),
                connector: "gmail".into(),
                slot: "primary".into(),
                generation: 2,
                lifecycle: crate::events::ConnectionLifecycle::Active,
                subject_ref: Some("sub_mo".into()),
                credential_version: Some("cred_2".into()),
                grant_revision: 1,
                selector_revision: 1,
                subject_inherited_ok: true,
                default_slot: Some("primary".into()),
                account_label: Some("mo@example.com".into()),
                provider_subject: None,
            }),
        )
        .await
        .expect("reconnect");
    assert!(srv.k.read(|s| crate::staging::verify_dispatch_fence(s, &binding)).is_err(), "stale generation must fail dispatch fence");
    // Bound outbound dispatch rejects stale generation without falling back to default account.
    assert!(srv.k.resolve_bound_dispatch_account("mo", "gmail", "primary", Some(1)).is_err(), "stale outbound generation must be rejected without default fallback");
    assert!(srv.k.resolve_bound_dispatch_account("mo", "gmail", "primary", Some(2)).is_ok());
}

#[tokio::test]
async fn legacy_unplanned_is_quarantined_and_before_dispatch_builds_before_dispatch_cutoff() {
    use crate::events::Ev;
    use crate::staging::Change;
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let at = Utc::now() + Duration::hours(1);

    // 1. Plan::before_dispatch == true constructs CutoffRule::BeforeDispatch.
    let bd_id = stage_conditional_item(&srv.k, at).await;
    let mut bd_item = srv.k.read(|s| s.staged.get(&bd_id).cloned()).unwrap();
    bd_item.id = "st_bd_1".into();
    if let Some(p) = bd_item.plan.as_mut() {
        p.before_dispatch = true;
    }
    srv.k.emit("kernel", Ev::Staged(Change::Created(Box::new(bd_item)))).await.unwrap();
    let cond = srv.k.read(|s| s.staged.get("st_bd_1").and_then(|i| srv.k.build_reply_condition_bound(s, i, 0))).expect("bound condition");
    assert_eq!(cond.cutoff, CutoffRule::BeforeDispatch, "before_dispatch plan must produce CutoffRule::BeforeDispatch");

    // 2. Historical Change::Unplanned puts the item into quarantine: plain Sent conflicts, Discarded clears it.
    let leg_id = stage_conditional_item(&srv.k, at).await;
    srv.k.emit("kernel", Ev::Staged(Change::Unplanned { id: leg_id.clone() })).await.unwrap();
    assert!(srv.k.read(|s| s.staged.is_legacy_unplanned(&leg_id)));
    let blocked = srv.k.resolve_staged_checked(&leg_id, Resolution::Sent, "person:mo", None, None).await.unwrap();
    assert!(matches!(blocked, crate::staging::routes::ResolveOutcome::Conflict(_)), "legacy unplanned item must be quarantined against plain Sent");
    let discarded = srv.k.resolve_staged_checked(&leg_id, Resolution::Discarded, "person:mo", None, None).await.unwrap();
    assert!(matches!(discarded, crate::staging::routes::ResolveOutcome::Ok(_)));
    assert!(!srv.k.read(|s| s.staged.is_legacy_unplanned(&leg_id)));

    // 3. Invalid slot strings (e.g. human-readable display labels) must be rejected, never mapped to primary.
    assert!(srv.k.resolve_bound_dispatch_account("mo", "gmail", "sam@work.com", None).is_err(), "display label must not silently map to primary");

    // 4. An intent whose recorded result has status == "unknown" must remain unresolved.
    let unk_id = stage_conditional_item(&srv.k, at).await;
    let unk_run = srv.k.read(|s| s.staged.get(&unk_id).unwrap().run.clone());
    let task_ev: Ev = serde_json::from_value(serde_json::json!({
        "kind": "task_created", "task": "t_unk", "run": unk_run, "person": "mo", "text": "send",
        "config": { "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 128,
            "budget": { "max_usd": 1.0, "max_actions": 5, "max_model_calls": 5 },
            "verifier": false, "instructions": "", "harness": "" }
    }))
    .unwrap();
    srv.k.emit("person:mo", task_ev).await.unwrap();
    srv.k
        .emit(
            "kernel",
            Ev::Intent(crate::events::IntentPayload {
                run: unk_run.clone(),
                call_id: "c_unk".into(),
                step_id: "s_unk".into(),
                key: "k_unk".into(),
                tool: "gmail__send_message".into(),
                input: serde_json::json!({}),
                issuer: "model".into(),
            }),
        )
        .await
        .unwrap();
    srv.k
        .emit(
            "kernel",
            Ev::ToolResult {
                run: unk_run,
                call_id: "c_unk".into(),
                key: Some("k_unk".into()),
                status: "unknown".into(),
                text: "network lost".into(),
                is_error: true,
                label: crate::tools::Label { untrusted: false, private: false },
                data: None,
                sources: vec![],
                check: false,
            },
        )
        .await
        .unwrap();
    srv.k
        .emit(
            "kernel",
            Ev::Staged(Change::DispatchAttempted {
                id: unk_id.clone(),
                reservation_id: "resv_unk".into(),
                operation_id: "op_unk".into(),
                attempt_generation: 1,
                intent_key: "k_unk".into(),
                at: Utc::now(),
            }),
        )
        .await
        .unwrap();
    assert!(
        srv.k.read(|s| crate::staging::condition_routes::is_dispatch_unresolved(s, s.staged.get(&unk_id).unwrap())),
        "unknown dispatch outcome must remain unresolved and block retry/cancellation"
    );
}

#[tokio::test]
async fn r09_bound_recovery_resend_requires_checked_attempt_generation_and_blocks_after_cancel() {
    use crate::boundary::DispatchBinding;
    use crate::events::Ev;
    use crate::staging::Change;
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let at = Utc::now() + Duration::hours(1);
    let sid = stage_conditional_item(&srv.k, at).await;

    // Issue an unconditional scoped reservation so we can test initial + recovery resend generations.
    srv.k
        .emit(
            "kernel",
            Ev::Staged(Change::EffectReserved {
                id: sid.clone(),
                reservation_id: "resv_r09".into(),
                operation_id: "op_r09".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: Utc::now(),
                unconditional: true,
                dispatch_at: None,
                mandate_rule_id: None,
            }),
        )
        .await
        .unwrap();
    let binding = DispatchBinding::new(sid.clone(), "resv_r09".into(), "op_r09".into(), 1);

    // Initial attempt commits generation 1.
    let g1 = srv.k.commit_bound_dispatch_attempt(&binding, None, "k_r09", false).await.unwrap().expect("initial attempt must pass");
    assert_eq!(g1, 1);

    // Recovery resend must also pass the checked writer and advance attempt_generation to 2.
    let g2 = srv.k.commit_bound_dispatch_attempt(&binding, None, "k_r09", true).await.unwrap().expect("authorized resend must commit fresh attempt generation");
    assert_eq!(g2, 2);
    assert_eq!(srv.k.read(|s| s.staged.get(&sid).and_then(|i| i.dispatch_attempt.as_ref()).map(|a| a.attempt_generation)), Some(2));

    // Once cancelled/resolved, a recovery resend MUST be rejected before any network I/O.
    srv.k.emit("kernel", Ev::Staged(Change::ReservationCancelled { id: sid.clone(), reservation_id: "resv_r09".into(), reason: "replied".into(), at: Utc::now() })).await.unwrap();
    assert!(srv.k.commit_bound_dispatch_attempt(&binding, None, "k_r09", true).await.unwrap().is_err(), "cancelled reservation must reject recovery resend");
}

#[tokio::test]
async fn r21_no_gen1_wait_fallback_and_immediate_terminal_hold_without_waiting_60m() {
    use crate::events::Ev;
    use crate::staging::Change;
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let now = Utc::now();
    // Stage a conditional item whose due time is now (deadline is still +60 minutes away).
    let sid = stage_conditional_item(&srv.k, now - Duration::seconds(5)).await;
    srv.k.emit("person:mo", Ev::Staged(Change::Approved { id: sid.clone(), by: "person:mo".into(), input: None, hash: None })).await.unwrap();

    // Without a projected wait in s.attention, build_reply_condition_bound MUST NOT fabricate generation 1.
    let cond = srv.k.read(|s| srv.k.build_reply_condition_bound(s, s.staged.get(&sid).unwrap(), 1)).unwrap();
    assert!(cond.linked_wait_generations.is_empty(), "must never fabricate generation 1 without a real WaitRecord");

    // Evaluating an approved conditional plan with AmbiguousScope / missing source MUST hold immediately (not wait 60 minutes).
    let item = srv.k.read(|s| s.staged.get(&sid).cloned()).unwrap();
    srv.k.execute_conditional_plan(&item, "person:mo", now).await;
    let held = srv.k.read(|s| s.staged.get(&sid).and_then(|i| i.plan.as_ref()).and_then(|p| p.hold.clone()));
    assert!(held.is_some(), "terminal UnknownReason must hold immediately instead of waiting 60 minutes");
}

#[tokio::test]
async fn execute_with_binding_allows_crash_recovery_resend_and_advances_attempt_generation() {
    use crate::apps::{AppTool, CallOutput};
    use crate::boundary::{Action, DispatchBinding, Issuer};
    use crate::events::{Ev, IntentPayload};
    use crate::staging::Change;
    use crate::transport::fake::Fake;
    use crate::transport::Kind;

    let fake = Fake {
        tools: vec![AppTool { name: "send_message".into(), description: "send mail".into(), input_schema: json!({ "type": "object" }), annotations: json!({}) }],
        ..Fake::new(Kind::Brokered)
    };
    fake.answers.lock().unwrap().push_back(Ok(CallOutput { text: "sent".into(), structured: None, is_error: false }));
    let (url, fake) = fake.install();

    let cfg = format!(
        r#"
[[connectors]]
name = "gmail"
url = "{url}"
auth = "none"
idempotency = "header"
audience = "public"
label = "private+untrusted"

[connectors.tools.send_message]
risk = "irreversible"
"#
    );
    let srv = crate::admin_app::tests::server_with(&cfg, |_| axum::Router::new()).await;
    let task_cfg = json!({
        "adapter": "mock", "model": "mock", "max_retries": 0, "max_tokens": 64,
        "budget": { "max_usd": 5.0, "max_actions": 10, "max_model_calls": 10 },
        "verifier": false, "instructions": "test", "harness": "test"
    });
    let task_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "t_b1", "run": "r_b1", "person": "mo", "text": "send", "config": task_cfg
    }))
    .unwrap();
    srv.k.emit("person:mo", task_ev).await.unwrap();

    let primary = crate::connectors::AccountRef::primary("mo");
    let prep = srv.k.prepare_connection_generation("gmail", &primary, "person:mo").await.unwrap();
    let id = crate::connectors::generation::extract_provider_identity(&json!({"sub": "sub_b1"}), None);
    srv.k.activate_connection_generation("gmail", &primary, &prep, &id, "cred_b1", Some("mo@example.com".into()), "person:mo").await.unwrap().unwrap();

    let sid = stage_conditional_item(&srv.k, Utc::now() + Duration::hours(1)).await;
    srv.k
        .emit(
            "kernel",
            Ev::Staged(Change::EffectReserved {
                id: sid.clone(),
                reservation_id: "resv_b1".into(),
                operation_id: "op_b1".into(),
                generation: 1,
                approval_revision: 1,
                by: "person:mo".into(),
                reserved_at: Utc::now(),
                unconditional: true,
                dispatch_at: None,
                mandate_rule_id: None,
            }),
        )
        .await
        .unwrap();
    let binding = DispatchBinding::new(sid.clone(), "resv_b1".into(), "op_b1".into(), 1).with_account("primary".into(), Some(prep.generation));
    let action = Action {
        run: "r_b1".into(),
        call_id: "call_b1".into(),
        step_id: "step_b1".into(),
        tool: "gmail__send_message".into(),
        input: json!({ "to": "jaz@example.com", "body": "hi" }),
        issuer: Issuer::Model,
    };
    let idem_key = crate::boundary::idempotency_key(&action.run, &action.step_id, &action.tool);
    // Simulate crash right after Attempt 1 committed Ev::Intent + DispatchAttempted (resv.consumed = true, no ToolResult).
    let intent_ev = Ev::Intent(IntentPayload {
        run: action.run.clone(),
        call_id: action.call_id.clone(),
        step_id: action.step_id.clone(),
        key: idem_key.clone(),
        tool: action.tool.clone(),
        input: action.input.clone(),
        issuer: "model".into(),
    });
    let g1 = srv.k.commit_bound_dispatch_attempt(&binding, Some(intent_ev), &idem_key, false).await.unwrap().unwrap();
    assert_eq!(g1, 1);

    // Recovery re-enters execute_with_binding: Step 5 MUST allow the resend, Step 6 reconciles, Step 8 commits gen 2.
    let res = srv.k.execute_with_binding(action, Some(binding)).await.unwrap();
    assert!(matches!(res, crate::boundary::Verdict::Done { is_error: false, .. }), "recovery resend through execute_with_binding must succeed, got: {res:?}");
    assert_eq!(fake.sent.lock().unwrap().len(), 1, "provider must be invoked once on recovery resend");
    assert_eq!(srv.k.read(|s| s.staged.get(&sid).and_then(|i| i.dispatch_attempt.as_ref()).map(|a| a.attempt_generation)), Some(2));
}
