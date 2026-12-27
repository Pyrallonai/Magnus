use super::*;
use crate::events::Ev;
use chrono::{Duration, Utc};
use serde_json::json;

#[test]
fn many_to_many_delivery_persists_all_four_links_and_rebuilds_due_index() {
    let now = Utc::now();
    let mut ledger = Ledger::default();
    // Messages A and B: A matches X and Y; B matches Y and Z -> 4 distinct links to 3 targets.
    let batch = Change::DeliveryBatch {
        v: 1,
        batch_id: "batch_1".into(),
        owner: "mo".into(),
        audience: "private".into(),
        binding_id: "bind_gmail".into(),
        cause: "registered_reply".into(),
        eligible_at: now,
        links: vec![
            DeliveryLink { link_id: "l_ax".into(), source_id: "msg_A".into(), source_revision: "r1".into(), target_id: "work_X".into(), wait_generation: 1, target: None },
            DeliveryLink { link_id: "l_ay".into(), source_id: "msg_A".into(), source_revision: "r1".into(), target_id: "work_Y".into(), wait_generation: 1, target: None },
            DeliveryLink { link_id: "l_by".into(), source_id: "msg_B".into(), source_revision: "r1".into(), target_id: "work_Y".into(), wait_generation: 1, target: None },
            DeliveryLink { link_id: "l_bz".into(), source_id: "msg_B".into(), source_revision: "r1".into(), target_id: "work_Z".into(), wait_generation: 1, target: None },
        ],
        ambient_count: 0,
        source_refs: vec!["msg_A".into(), "msg_B".into()],
    };
    ledger.apply(&batch, now);
    // Replaying identical batch deduplicates cleanly.
    ledger.apply(&batch, now);

    assert_eq!(ledger.pending_for_owner("mo").len(), 4);
    assert_eq!(ledger.pending_for_target("work_X").len(), 1);
    assert_eq!(ledger.pending_for_target("work_Y").len(), 2);
    assert_eq!(ledger.pending_for_target("work_Z").len(), 1);

    let mut idx = ledger.rebuild_due_index();
    assert_eq!(idx.len(), 4);
    let mut targets = Vec::new();
    while let Some(entry) = idx.pop_due(now) {
        targets.push(entry.target);
    }
    assert_eq!(targets, vec!["l_ax", "l_ay", "l_by", "l_bz"]);
}

#[test]
fn partial_settlement_splits_covered_and_uncovered_links_and_fences_stale_leases() {
    let now = Utc::now();
    let mut ledger = Ledger::default();
    ledger.apply(
        &Change::DeliveryBatch {
            v: 1,
            batch_id: "b1".into(),
            owner: "mo".into(),
            audience: "private".into(),
            binding_id: "bind_1".into(),
            cause: "registered_reply".into(),
            eligible_at: now,
            links: vec![
                DeliveryLink {
                    link_id: "l1".into(),
                    source_id: "m1".into(),
                    source_revision: "rev_1".into(),
                    target_id: "w1".into(),
                    wait_generation: 1,
                    target: Some(DeliveryTarget::Reply { objective_id: "w1".into(), wait_id: "wait_1".into(), wait_generation: 1 }),
                },
                DeliveryLink {
                    link_id: "l2".into(),
                    source_id: "m2".into(),
                    source_revision: "rev_2".into(),
                    target_id: "w1".into(),
                    wait_generation: 1,
                    target: Some(DeliveryTarget::Reply { objective_id: "w1".into(), wait_id: "wait_1".into(), wait_generation: 1 }),
                },
            ],
            ambient_count: 0,
            source_refs: vec!["m1".into(), "m2".into()],
        },
        now,
    );

    // R19: Unclaimed link cannot be settled by a forged DeliverySettled event.
    ledger.apply(
        &Change::DeliverySettled {
            v: 1,
            claim_id: "c_forged".into(),
            owner: "mo".into(),
            generation: 1,
            covered_link_ids: vec!["l1".into()],
            uncovered_link_ids: vec![],
            receipt_kind: "forged".into(),
        },
        now,
    );
    assert_eq!(ledger.link("l1").unwrap().state, DeliveryState::Pending, "unclaimed link must ignore DeliverySettled");

    // Worker generation 2 claims both links.
    ledger.apply(
        &Change::DeliveryLease {
            v: 1,
            claim_id: "c_gen2".into(),
            owner: "mo".into(),
            generation: 2,
            attempt: 1,
            link_ids: vec!["l1".into(), "l2".into()],
            expires_at: now + Duration::minutes(5),
            run_id: Some("run_2".into()),
            state: LeaseState::Claimed,
            reason: None,
        },
        now,
    );
    // Stale worker generation 1 cannot abandon or hijack generation 2's claim.
    ledger.apply(
        &Change::DeliveryLease {
            v: 1,
            claim_id: "c_gen1".into(),
            owner: "mo".into(),
            generation: 1,
            attempt: 1,
            link_ids: vec!["l1".into()],
            expires_at: now + Duration::minutes(5),
            run_id: Some("run_1".into()),
            state: LeaseState::Abandoned,
            reason: Some("stale".into()),
        },
        now,
    );
    assert_eq!(ledger.link("l1").unwrap().state, DeliveryState::Claimed);
    assert_eq!(ledger.link("l1").unwrap().claim_generation, 2);

    // R19: Wrong generation (higher OR lower) or wrong claim_id cannot settle active claim.
    ledger.apply(
        &Change::DeliverySettled {
            v: 1,
            claim_id: "c_gen2".into(),
            owner: "mo".into(),
            generation: 3,
            covered_link_ids: vec!["l1".into()],
            uncovered_link_ids: vec![],
            receipt_kind: "wrong_gen".into(),
        },
        now + Duration::seconds(5),
    );
    assert_eq!(ledger.link("l1").unwrap().state, DeliveryState::Claimed, "mismatched higher generation must not settle");

    // Partial settlement with exact claim_id + generation: l1 covered -> Settled; l2 uncovered -> Pending.
    ledger.apply(
        &Change::DeliverySettled {
            v: 1,
            claim_id: "c_gen2".into(),
            owner: "mo".into(),
            generation: 2,
            covered_link_ids: vec!["l1".into()],
            uncovered_link_ids: vec!["l2".into()],
            receipt_kind: "response".into(),
        },
        now + Duration::seconds(10),
    );
    assert_eq!(ledger.link("l1").unwrap().state, DeliveryState::Settled);
    assert_eq!(ledger.link("l2").unwrap().state, DeliveryState::Pending);

    // Replaying an uncovered release on an already-settled link must NOT revert it.
    ledger.apply(
        &Change::DeliverySettled {
            v: 1,
            claim_id: "c_gen2".into(),
            owner: "mo".into(),
            generation: 2,
            covered_link_ids: vec![],
            uncovered_link_ids: vec!["l1".into()],
            receipt_kind: "response".into(),
        },
        now + Duration::seconds(11),
    );
    assert_eq!(ledger.link("l1").unwrap().state, DeliveryState::Settled);
}

#[test]
fn ambient_gathering_anchors_to_first_pending_item_and_zero_disables() {
    let t0 = Utc::now();
    let mut ledger = Ledger::default();
    let batch = |id: &str, at: DateTime<Utc>| Change::DeliveryBatch {
        v: 1,
        batch_id: id.into(),
        owner: "mo".into(),
        audience: "private".into(),
        binding_id: "bind_1".into(),
        cause: "ambient".into(),
        eligible_at: at,
        links: vec![DeliveryLink {
            link_id: format!("l_{id}"),
            source_id: id.into(),
            source_revision: "r1".into(),
            target_id: "ambient".into(),
            wait_generation: 0,
            target: Some(DeliveryTarget::Ambient { audience: "private".into() }),
        }],
        ambient_count: 1,
        source_refs: vec![id.into()],
    };
    ledger.apply(&batch("m1", t0), t0);
    // Sustained arrival 8 minutes later MUST NOT reset the 10-minute window!
    ledger.apply(&batch("m2", t0 + Duration::minutes(8)), t0 + Duration::minutes(8));
    assert_eq!(ledger.first_pending_ambient_at("mo"), Some(t0));
    assert!(ledger.ambient_gathering("mo", t0 + Duration::minutes(9), 10));
    assert!(!ledger.ambient_gathering("mo", t0 + Duration::minutes(10), 10), "window must close 10m after FIRST pending item");
    assert!(!ledger.ambient_gathering("mo", t0 + Duration::seconds(1), 0), "0 disables gathering");
}

#[test]
fn initiative_backoff_caps_at_max_intervals_and_persists_via_event_replay() {
    let t0 = Utc::now();
    let mut init = InitiativeState::default();
    assert!(init.is_eligible(t0));
    init.record_yield(t0, true, 15, 4);
    assert_eq!(init.next_eligible_at, Some(t0 + Duration::minutes(15)));
    init.record_yield(t0 + Duration::minutes(15), true, 15, 4);
    assert_eq!(init.next_eligible_at, Some(t0 + Duration::minutes(45)));
    for _ in 0..5 {
        init.record_yield(t0, true, 15, 4);
    }
    assert_eq!(init.next_eligible_at, Some(t0 + Duration::minutes(60)), "capped at 4 * 15m");

    // R20: Durable Change::InitiativeUpdated survives full event replay and resets on new DeliveryBatch.
    let mut ledger = Ledger::default();
    let ev = Change::InitiativeUpdated {
        v: 1,
        owner: "mo".into(),
        consecutive_empty_yields: init.consecutive_empty_yields,
        last_yield_at: init.last_yield_at,
        next_eligible_at: init.next_eligible_at,
    };
    let wire = serde_json::to_value(&ev).unwrap();
    let decoded: Change = serde_json::from_value(wire).unwrap();
    ledger.apply(&decoded, t0);
    assert_eq!(ledger.initiative("mo").unwrap().consecutive_empty_yields, init.consecutive_empty_yields);
    assert!(!ledger.initiative("mo").unwrap().is_eligible(t0 + Duration::minutes(30)));
    assert!(ledger.initiative("mo").unwrap().is_eligible(t0 + Duration::minutes(60)));

    ledger.reset_initiative_for_new_scope("mo", t0 + Duration::minutes(5));
    assert_eq!(ledger.initiative("mo").unwrap().consecutive_empty_yields, 0);
    assert!(ledger.initiative("mo").unwrap().is_eligible(t0 + Duration::minutes(5)));
}

#[test]
fn attention_content_fields_strip_and_replay_cleanly() {
    let ev = Ev::Attention(Change::WaitChanged {
        v: 1,
        owner: "mo".into(),
        objective_id: "w1".into(),
        objective_revision: 1,
        wait_id: "wait_1".into(),
        generation: 1,
        source_app: Some("gmail".into()),
        due_at: Some(Utc::now()),
        expires_at: None,
        active: true,
        selector: Some(json!({ "from": "jaz@example.com" })),
    });
    let (record, content) = crate::log::split(serde_json::to_value(&ev).unwrap());
    assert!(record.get("selector").is_none());
    assert_eq!(content.unwrap().body["selector"]["from"], "jaz@example.com");
    assert!(serde_json::from_value::<Ev>(record).is_ok(), "stripped WaitChanged must replay");
}

#[test]
fn r18_build_claim_caps_to_25_visible_refs_leaving_remainder_pending() {
    let now = Utc::now();
    let items: Vec<DeliveryItem> = (0..30)
        .map(|i| DeliveryItem {
            link_id: format!("dlink_{i:02}"),
            batch_id: "dbatch_1".into(),
            owner: "mo".into(),
            audience: "private".into(),
            binding_id: "legacy:mo:gmail:list_messages".into(),
            cause: "ambient".into(),
            source_id: format!("msg_{i}"),
            source_revision: format!("rev_{i}"),
            target_id: "ambient".into(),
            wait_generation: 0,
            target: DeliveryTarget::Ambient { audience: "private".into() },
            eligible_at: now + Duration::seconds(i),
            state: DeliveryState::Pending,
            claim_id: None,
            claim_generation: 0,
            claim_expires_at: None,
            run_id: None,
            attempt: 0,
        })
        .collect();
    let claim = super::runtime::build_claim("mo", &items, now);
    assert_eq!(claim.link_ids.len(), super::runtime::MAX_VISIBLE_REFS_PER_CLAIM, "claim must never exceed 25 visible refs");
    assert_eq!(claim.link_ids.first().map(String::as_str), Some("dlink_00"));
    assert_eq!(claim.link_ids.last().map(String::as_str), Some("dlink_24"));

    let formatted = super::runtime::format_delivery_refs(&items[..25], 5);
    assert!(formatted.contains("source=msg_0 rev=rev_0 feed=legacy:mo:gmail:list_messages"), "{formatted}");
    assert!(formatted.contains("5 additional pending items remain queued"), "{formatted}");
}

#[tokio::test]
async fn open_work_emits_wait_changed_into_due_index_and_memory_watermark_survives_and_erases() {
    let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    let task_id = "t_wait_1".to_string();
    let run_id = "r_wait_1".to_string();
    let cfg = json!({
        "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 1024,
        "budget": { "max_usd": 5.0, "max_actions": 10, "max_model_calls": 10 },
        "verifier": false, "instructions": "test", "harness": "test"
    });
    let task_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": task_id, "run": run_id, "person": "mo", "text": "wait test", "config": cfg
    }))
    .unwrap();
    s.k.emit("person:mo", task_ev).await.unwrap();
    let due_str = (Utc::now() + Duration::minutes(10)).to_rfc3339();
    let create_action = crate::boundary::Action {
        run: run_id.clone(),
        call_id: "c_ws1".into(),
        step_id: "s_ws1".into(),
        tool: "work".into(),
        input: json!({ "action": "create", "what": "await vendor quote" }),
        issuer: crate::boundary::Issuer::Model,
    };
    let (_, is_err, data) = s.k.work_tool(&create_action, "k_ws1").await.unwrap();
    assert!(!is_err);
    let work_id = data.unwrap()["id"].as_str().unwrap().to_string();

    let wait_action = crate::boundary::Action {
        run: run_id.clone(),
        call_id: "c_att1".into(),
        step_id: "s_att1".into(),
        tool: "attention".into(),
        input: json!({
            "action": "register",
            "work_id": work_id,
            "by": due_str,
            "source": { "app": "gmail", "thread": "thr_w1" }
        }),
        issuer: crate::boundary::Issuer::Model,
    };
    let (_, is_err, wdata) = s.k.attention_tool(&wait_action, "k_att1").await.unwrap();
    assert!(!is_err);
    let wait_id = wdata.unwrap()["wait_id"].as_str().unwrap().to_string();

    // WaitChanged must be projected into s.attention AND indexed as DueKind::WaitDue.
    let wait = s.k.read(|st| st.attention.wait(&wait_id).cloned()).expect("WaitChanged must be emitted by attention_tool");
    assert!(wait.active && wait.generation == 1);
    let idx = s.k.due_index_snapshot();
    assert!(idx.due_at(Utc::now() + Duration::hours(1)).iter().any(|e| e.kind == DueKind::WaitDue && e.target == wait_id));
    assert!(idx.due_at(Utc::now() + Duration::hours(24)).iter().any(|e| e.kind == DueKind::Initiative && e.owner == "mo"));

    // Dropping open work cancels the active wait and advances its generation.
    assert!(s.k.drop_open_work("mo", &work_id).await.unwrap());
    let wait2 = s.k.read(|st| st.attention.wait(&wait_id).cloned()).unwrap();
    assert!(!wait2.active && wait2.generation == 2);

    // Durable Ev::MemoryWatermark projects monotonically into State and erases on forget.
    s.k.emit("kernel:memory_pass", Ev::MemoryWatermark(crate::events::MemoryWatermarkPayload { person: "mo".into(), seq: 42 })).await.unwrap();
    assert_eq!(s.k.read(|st| st.memory_watermarks.get("mo").copied()), Some(42));
    s.k.emit("kernel:memory_pass", Ev::MemoryWatermark(crate::events::MemoryWatermarkPayload { person: "mo".into(), seq: 10 })).await.unwrap();
    assert_eq!(s.k.read(|st| st.memory_watermarks.get("mo").copied()), Some(42), "watermark must be monotonic");
    let mut state_clone = crate::state::State::default();
    state_clone.apply(&crate::log::Event {
        seq: 1,
        at: Utc::now(),
        actor: "kernel".into(),
        ev: Ev::MemoryWatermark(crate::events::MemoryWatermarkPayload { person: "mo".into(), seq: 42 }),
    });
    state_clone.forget_person("mo");
    assert!(!state_clone.memory_watermarks.contains_key("mo"), "forget_person must erase memory_watermarks");
}

#[tokio::test]
async fn concurrent_drain_pending_deliveries_claims_each_link_at_most_once() {
    let s = crate::admin_app::tests::server_with("[proactive]\non = true\narrival_gather_minutes = 0\n", |_| axum::Router::new()).await;
    let now = Utc::now();
    s.k.emit(
        "kernel",
        Ev::Attention(Change::DeliveryBatch {
            v: 1,
            batch_id: "dbatch_race".into(),
            owner: "mo".into(),
            audience: "private".into(),
            binding_id: "legacy:mo:mail:list_inbox".into(),
            cause: "ambient".into(),
            eligible_at: now - Duration::seconds(1),
            links: vec![DeliveryLink {
                link_id: "dlink_race_1".into(),
                source_id: "msg_race".into(),
                source_revision: "rev_1".into(),
                target_id: "ambient".into(),
                wait_generation: 0,
                target: Some(DeliveryTarget::Ambient { audience: "private".into() }),
            }],
            ambient_count: 1,
            source_refs: vec!["msg_race".into()],
        }),
    )
    .await
    .unwrap();

    // Race two concurrent drains against the exact same pending link.
    let k1 = s.k.clone();
    let k2 = s.k.clone();
    let ((), ()) = tokio::join!(k1.drain_pending_deliveries(now), k2.drain_pending_deliveries(now));

    let events = s.k.log.load().await.unwrap();
    let leases = events.iter().filter(|e| matches!(&e.ev, Ev::Attention(Change::DeliveryLease { state: LeaseState::Claimed, .. }))).count();
    let wakes = events.iter().filter(|e| matches!(&e.ev, Ev::ReviewWoken { person, .. } if person == "mo")).count();
    assert_eq!(leases, 1, "concurrent drains must emit strictly 1 DeliveryLease");
    assert_eq!(wakes, 1, "concurrent drains must emit strictly 1 ReviewWoken");
}

#[tokio::test]
async fn overflow_reply_links_beyond_25_continue_draining_on_next_batch() {
    let s = crate::admin_app::tests::server_with("[proactive]\non = true\narrival_gather_minutes = 0\n", |_| axum::Router::new()).await;
    let now = Utc::now();
    // Create an open work item.
    s.k.emit(
        "kernel",
        Ev::OpenWork(crate::open_work::Change::CommandApplied(Box::new(crate::open_work::CommandApplied {
            v: 1,
            id: "work_ovf".into(),
            person: "mo".into(),
            run: None,
            command_id: "cmd_ovf_create".into(),
            command_digest: "dig_ovf".into(),
            expected_revision: 0,
            resulting_revision: 1,
            operation: crate::open_work::WorkOp::Create {
                goal_ref: None,
                task: None,
                thread: None,
                label: crate::tools::Label::default(),
                max_lineage_usd: None,
                channel_origin: None,
            },
            what: "Track 30 vendor replies".into(),
            waiting_from: String::new(),
            note: String::new(),
            reason: String::new(),
            blocker_summary: String::new(),
        }))),
    )
    .await
    .unwrap();

    // Ingest 30 RegisteredReply links targeting `work_ovf`.
    let links: Vec<DeliveryLink> = (0..30)
        .map(|i| DeliveryLink {
            link_id: format!("rlink_{i:02}"),
            source_id: format!("msg_{i:02}"),
            source_revision: "1".into(),
            target_id: "work_ovf".into(),
            wait_generation: 1,
            target: Some(DeliveryTarget::Reply { objective_id: "work_ovf".into(), wait_id: "w_ovf".into(), wait_generation: 1 }),
        })
        .collect();
    s.k.emit(
        "kernel",
        Ev::Attention(Change::DeliveryBatch {
            v: 1,
            batch_id: "dbatch_ovf".into(),
            owner: "mo".into(),
            audience: "private".into(),
            binding_id: "legacy:mo:gmail:list_messages".into(),
            cause: "reply".into(),
            eligible_at: now - Duration::seconds(2),
            links,
            ambient_count: 0,
            source_refs: vec![],
        }),
    )
    .await
    .unwrap();

    // Batch 1 drains 25 links and marks `Why::Replied` on `work_ovf`.
    s.k.drain_pending_deliveries(now).await;
    let pending_after_1 = s.k.read(|st| st.attention.pending_for_owner("mo").len());
    assert_eq!(pending_after_1, 5, "batch 1 must claim 25 links and leave 5 pending");

    // Settle batch 1 and finish its review run so batch 2 can drain.
    let run1 = s.k.read(|st| st.runs.values().find(|r| r.person == "mo").map(|r| r.id.clone())).expect("review run 1 started");
    let settle_evs = s.k.read(|st| crate::run::disposition::build_atomic_settlement_events(st, &run1, true));
    for (actor, ev) in settle_evs {
        s.k.emit(&actor, ev).await.unwrap();
    }
    s.k.emit("kernel", Ev::Completed { run: run1, summary: "handled batch 1".into(), view: None, spoken: None }).await.unwrap();

    // Batch 2 MUST drain the remaining 5 links instead of wedging on `Why::Replied`.
    s.k.drain_pending_deliveries(now + Duration::seconds(1)).await;
    let pending_after_2 = s.k.read(|st| st.attention.pending_for_owner("mo").len());
    assert_eq!(pending_after_2, 0, "overflow reply links 26..30 must drain cleanly on batch 2");
}

#[tokio::test]
async fn standalone_attention_waits_wake_on_timer_and_reply_and_external_cancel_releases_lease() {
    let s = crate::admin_app::tests::server_with("[proactive]\non = true\narrival_gather_minutes = 0\n", |_| axum::Router::new()).await;
    let cfg = json!({
        "adapter": "mock", "model": "mock", "max_retries": 0, "max_tokens": 64,
        "budget": { "max_usd": 5.0, "max_actions": 10, "max_model_calls": 10 },
        "verifier": false, "instructions": "test", "harness": "test"
    });
    let task_ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": "t_sa", "run": "r_sa", "person": "mo", "text": "standalone wait test", "config": cfg
    }))
    .unwrap();
    s.k.emit("person:mo", task_ev).await.unwrap();

    // 1. Standalone timer wait (no work_id) wakes once when due and deactivates itself.
    let due_str = (Utc::now() - Duration::minutes(1)).to_rfc3339();
    let timer_act = crate::boundary::Action {
        run: "r_sa".into(),
        call_id: "c_sa1".into(),
        step_id: "s_sa1".into(),
        tool: "attention".into(),
        input: json!({ "action": "register", "by": due_str }),
        issuer: crate::boundary::Issuer::Model,
    };
    let (_, is_err, tdata) = s.k.attention_tool(&timer_act, "k_sa_timer").await.unwrap();
    assert!(!is_err);
    let timer_wait_id = tdata.unwrap()["wait_id"].as_str().unwrap().to_string();
    assert!(s.k.read(|st| st.open_work.get(&timer_wait_id).is_none()), "standalone wait has no open_work item");

    s.k.drain_pending_deliveries(Utc::now()).await;
    assert!(!s.k.read(|st| st.attention.wait(&timer_wait_id).unwrap().active), "standalone timer wait must deactivate after firing once");
    let wake_run = s.k.read(|st| st.runs.values().find(|r| r.id != "r_sa" && r.person == "mo").map(|r| r.id.clone())).expect("standalone timer wait must start a review run");
    s.k.emit("kernel", Ev::Completed { run: wake_run, summary: "done".into(), view: None, spoken: None }).await.unwrap();

    // 2. Standalone reply wait (no work_id) matches inbound mail via recalled selector and drains a reply wake.
    let reply_act = crate::boundary::Action {
        run: "r_sa".into(),
        call_id: "c_sa2".into(),
        step_id: "s_sa2".into(),
        tool: "attention".into(),
        input: json!({ "action": "register", "source": { "app": "gmail", "from": "vip@partner.example" } }),
        issuer: crate::boundary::Issuer::Model,
    };
    let (_, is_err, rdata) = s.k.attention_tool(&reply_act, "k_sa_reply").await.unwrap();
    assert!(!is_err);
    let reply_wait_id = rdata.unwrap()["wait_id"].as_str().unwrap().to_string();

    let after_reg = Utc::now() + Duration::seconds(1);
    let news = vec![("msg_vip_1".into(), json!({ "from": "vip@partner.example", "subject": "Urgent" }))];
    let matched = s.k.open_work_replies("mo", "gmail", &news, Some(after_reg)).await.unwrap();
    assert_eq!(matched, vec![(reply_wait_id.clone(), "msg_vip_1".into())], "standalone reply wait must match inbound mail");
    s.k.commit_watch_matches_atomic("mo", "gmail", "list_messages", vec!["msg_vip_1".into()], &news, &matched, false, after_reg).await.unwrap();
    s.k.drain_pending_deliveries(after_reg).await;
    let claimed_run = s.k.read(|st| st.attention.pending_for_owner("mo").len());
    assert_eq!(claimed_run, 0, "standalone reply link must be claimed by a review wake");

    // 3. External run cancellation (`cancel_tree`) immediately releases the claimed DeliveryLease back to Pending (not waiting 900s TTL).
    let active_review =
        s.k.read(|st| st.runs.values().find(|r| r.person == "mo" && r.status == crate::state::Status::Running && r.id != "r_sa").map(|r| r.id.clone()))
            .expect("claimed review run is running");
    s.k.cancel_tree(&active_review, vec![("person:mo", Ev::Cancelled { run: active_review.clone(), source: Some("button".into()), turn: None })]).await.unwrap();
    let pending_after_cancel = s.k.read(|st| st.attention.pending_for_owner("mo").len());
    assert_eq!(pending_after_cancel, 1, "external cancellation must immediately release active DeliveryLease back to Pending");
}
