use super::*;
use serde_json::json;

#[test]
fn payments_and_destructive_actions_are_never_stageable() {
    assert!(classify_stageable("payments", "pay", Risk::Financial, &json!({})).is_none());
    assert!(classify_stageable("github", "github__delete_repo", Risk::Irreversible, &json!({})).is_none());
    assert!(classify_stageable("drive", "drive__make_public", Risk::Irreversible, &json!({})).is_none());
    assert!(classify_stageable("computer", "add_computer_destination", Risk::ReversibleWrite, &json!({})).is_none());
}

#[test]
fn email_calendar_and_chat_sends_map_to_expected_stage_kinds() {
    assert_eq!(classify_stageable("gmail", "gmail__send_draft", Risk::Irreversible, &json!({ "draft_id": "d1" })), Some(StageKind::NativeDraft { draft_id: Some("d1".into()) }));
    assert_eq!(classify_stageable("calendar", "calendar__create_event", Risk::Irreversible, &json!({})), Some(StageKind::CalendarSilentEvent));
    assert_eq!(classify_stageable("slack", "slack__post", Risk::Irreversible, &json!({})), Some(StageKind::MagnusHeld));
    assert_eq!(classify_stageable("google", "google__chat_send_message", Risk::Irreversible, &json!({})), Some(StageKind::MagnusHeld));
    assert_eq!(
        classify_stageable("google", "google__gmail_send_draft", Risk::Irreversible, &json!({ "draft_id": "d1" })),
        Some(StageKind::NativeDraft { draft_id: Some("d1".into()) })
    );
    assert_eq!(classify_stageable("microsoft", "microsoft__calendar_respond_to_event", Risk::Irreversible, &json!({})), Some(StageKind::CalendarSilentEvent));
    assert_eq!(
        classify_stageable("microsoft", "microsoft__outlook_send_draft", Risk::Irreversible, &json!({ "draft_id": "d2" })),
        Some(StageKind::NativeDraft { draft_id: Some("d2".into()) })
    );
}

#[test]
fn non_connector_and_metadata_writes_are_never_stageable() {
    assert!(classify_stageable("browser", "browser_sign_in", Risk::ReversibleWrite, &json!({ "identity": "idn_1" })).is_none());
    assert!(classify_stageable("local", "local_exec", Risk::Irreversible, &json!({ "command": "curl x", "network": true })).is_none());
    assert!(classify_stageable("google", "google__gmail_label_message", Risk::ReversibleWrite, &json!({})).is_none());
    assert!(classify_stageable("google", "google__calendar_set_color", Risk::ReversibleWrite, &json!({})).is_none());
}

#[test]
fn reversible_work_connector_writes_stage_as_magnus_held() {
    assert_eq!(classify_stageable("github", "github__create_issue", Risk::ReversibleWrite, &json!({})), Some(StageKind::MagnusHeld));
    assert_eq!(classify_stageable("linear", "linear__update_issue", Risk::ReversibleWrite, &json!({})), Some(StageKind::MagnusHeld));
    assert_eq!(classify_stageable("crm", "crm__comment_record", Risk::ReversibleWrite, &json!({})), Some(StageKind::MagnusHeld));
    assert!(classify_stageable("github", "github__create_issue", Risk::Irreversible, &json!({})).is_none());
}

#[test]
fn resolution_accepts_both_edited_and_send_edited_wire_aliases() {
    let r1: Resolution = serde_json::from_value(json!("edited")).unwrap();
    let r2: Resolution = serde_json::from_value(json!("send_edited")).unwrap();
    assert_eq!(r1, Resolution::Edited);
    assert_eq!(r2, Resolution::Edited);
}

#[test]
fn a_staged_items_event_reads_back_as_written() {
    let item = StagedItem {
        id: "st1".into(),
        run: "r1".into(),
        task: "t1".into(),
        person: "alice".into(),
        tool: "gmail__send_draft".into(),
        app: "gmail".into(),
        app_title: None,
        account: None,
        kind: StageKind::NativeDraft { draft_id: Some("d1".into()) },
        sentence: "s".into(),
        input: json!({ "draft_id": "d1" }),
        shown: None,
        provenance: vec![],
        created_at: Utc::now(),
        resolution: None,
        grant_id: None,
        hash: None,
        plan: None,
        revision: 0,
        condition: None,
        condition_deadline: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    };
    let ev = crate::events::Ev::Staged(Change::Created(Box::new(item)));
    let stored = serde_json::to_value(&ev).unwrap();
    let read: crate::events::Ev = serde_json::from_value(stored.clone()).unwrap_or_else(|e| panic!("{e}: {stored}"));
    assert_eq!(serde_json::to_value(&read).unwrap(), stored);
    assert_eq!(stored["kind"], "staged", "the event's tag was replaced: {stored}");
    let mut old = stored.clone();
    old["kind"] = old["stage_kind"].take();
    old.as_object_mut().unwrap().remove("stage_kind");
    let was = crate::log::parse_event(&old).unwrap().unwrap_or_else(|| panic!("the old form was skipped: {old}"));
    assert_eq!(serde_json::to_value(&was).unwrap(), stored);
}

#[test]
fn a_staged_items_words_are_content_and_read_once_deleted() {
    let fields = crate::events::content_fields("staged");
    for f in ["sentence", "input", "shown", "provenance"] {
        assert!(fields.contains(&f), "a staged item's {f} is not content");
    }
    let item = json!({ "kind": "staged", "change": "created", "id": "st1", "run": "r1", "task": "t1", "person": "alice", "tool": "gmail__send_draft", "app": "gmail", "stage_kind": { "kind": "magnus_held" }, "created_at": "2026-11-24T00:00:00Z" });
    assert!(matches!(crate::log::parse_event(&item), Ok(Some(_))), "a staged item with its words deleted does not read");
}

#[test]
fn ledger_closes_staged_items_on_resolution() {
    let mut ledger = Ledger::default();
    let item = StagedItem {
        id: "st1".into(),
        run: "r1".into(),
        task: "t1".into(),
        person: "alice".into(),
        tool: "gmail__send_draft".into(),
        app: "gmail".into(),
        app_title: Some("Gmail".into()),
        account: None,
        kind: StageKind::NativeDraft { draft_id: Some("d1".into()) },
        sentence: "Magnus wants to send draft in Gmail, to bob@vendor.com.".into(),
        input: json!({ "draft_id": "d1" }),
        shown: None,
        provenance: vec![DestinationProvenance { destination: "bob@vendor.com".into(), source: "From untrusted email".into() }],
        created_at: Utc::now(),
        resolution: None,
        grant_id: None,
        hash: None,
        plan: None,
        revision: 0,
        condition: None,
        condition_deadline: None,
        reservation: None,
        dispatch_attempt: None,
        commands: Default::default(),
    };
    ledger.apply(&Change::Created(Box::new(item)));
    assert_eq!(ledger.open_for("alice").len(), 1);
    ledger.apply(&Change::Resolved { id: "st1".into(), outcome: Resolution::SentExternally, by: "reconciler".into(), grant_id: None });
    assert!(ledger.open_for("alice").is_empty());
    assert_eq!(ledger.get("st1").and_then(|i| i.resolution), Some(Resolution::SentExternally));
}
