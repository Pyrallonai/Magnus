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
            DeliveryLink { link_id: "l_ax".into(), source_id: "msg_A".into(), source_revision: "r1".into(), target_id: "work_X".into(), wait_generation: 1 },
            DeliveryLink { link_id: "l_ay".into(), source_id: "msg_A".into(), source_revision: "r1".into(), target_id: "work_Y".into(), wait_generation: 1 },
            DeliveryLink { link_id: "l_by".into(), source_id: "msg_B".into(), source_revision: "r1".into(), target_id: "work_Y".into(), wait_generation: 1 },
            DeliveryLink { link_id: "l_bz".into(), source_id: "msg_B".into(), source_revision: "r1".into(), target_id: "work_Z".into(), wait_generation: 1 },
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
                DeliveryLink { link_id: "l1".into(), source_id: "m1".into(), source_revision: "1".into(), target_id: "w1".into(), wait_generation: 1 },
                DeliveryLink { link_id: "l2".into(), source_id: "m2".into(), source_revision: "1".into(), target_id: "w1".into(), wait_generation: 1 },
            ],
            ambient_count: 0,
            source_refs: vec!["m1".into(), "m2".into()],
        },
        now,
    );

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

    // Partial settlement: l1 covered -> Settled; l2 uncovered -> Pending.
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
        links: vec![DeliveryLink { link_id: format!("l_{id}"), source_id: id.into(), source_revision: "1".into(), target_id: "ambient".into(), wait_generation: 0 }],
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
fn initiative_backoff_caps_at_max_intervals_and_resets_on_new_scope() {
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
    init.reset_for_new_scope(t0 + Duration::minutes(5));
    assert_eq!(init.consecutive_empty_yields, 0);
    assert!(init.is_eligible(t0 + Duration::minutes(5)));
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
fn format_delivery_refs_emits_exact_source_ids_revisions_and_omitted_count() {
    let now = Utc::now();
    let items: Vec<DeliveryItem> = (0..30)
        .map(|i| DeliveryItem {
            link_id: format!("dlink_{i}"),
            batch_id: "dbatch_1".into(),
            owner: "mo".into(),
            audience: "private".into(),
            binding_id: "legacy:mo:gmail:list_messages".into(),
            cause: "ambient".into(),
            source_id: format!("msg_{i}"),
            source_revision: format!("rev_{i}"),
            target_id: "ambient".into(),
            wait_generation: 0,
            eligible_at: now,
            state: DeliveryState::Pending,
            claim_id: None,
            claim_generation: 0,
            claim_expires_at: None,
            run_id: None,
            attempt: 0,
        })
        .collect();
    let formatted = super::runtime::format_delivery_refs(&items);
    assert!(formatted.contains("source=msg_0 rev=rev_0 feed=legacy:mo:gmail:list_messages"), "{formatted}");
    assert!(formatted.contains("5 additional references omitted"), "{formatted}");
}
