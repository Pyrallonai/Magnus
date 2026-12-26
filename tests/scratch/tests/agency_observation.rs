//! S13 (Order 0a): interactive reads stay isolated from observation state, and
//! planned send approvals/edits never dispatch or mutate native drafts on replay.

use magnus_invariants::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn secs_from_now(s: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn chat(api: &Api, text: &str) {
    let (st, v) = api.post("/v1/chat", json!({ "text": text })).await;
    assert_eq!(st.as_u16(), 201, "{v}");
    let t = api.wait_settled(v["task_id"].as_str().unwrap()).await;
    assert_eq!(t["status"], "completed", "{t}");
}

async fn planned(api: &Api) -> Vec<Value> {
    let (_, v) = api.get("/v1/staged").await;
    v["items"].as_array().cloned().unwrap_or_default().into_iter().filter(|i| !i["plan"].is_null()).collect()
}

/// Interactive searches against a watched mail tool — with identical watch
/// arguments, narrowed scope, and urgent text — must never mutate watch state
/// or wake a background review.
#[tokio::test(flavor = "multi_thread")]
async fn s13_interactive_searches_do_not_mutate_watch_state() {
    let text = json!({ "type": "string" });
    let mail = FakeMcp::builder()
        .world("inbox", json!([{ "id": "m1", "from": "alice@corp.example", "subject": "Initial", "body": "Baseline." }]))
        .tool("list_inbox", "List inbox messages.", json!({ "type": "object", "properties": { "query": text } }), |w, _, _| mcp::ok(json!({ "messages": w["inbox"] })))
        .start()
        .await;

    let unexpected_calls = Arc::new(AtomicUsize::new(0));
    let unexpected = unexpected_calls.clone();
    let m = FakeModel::start(script(move |c| {
        let unexpected = unexpected.clone();
        async move {
            let body = c.text();
            if body.contains("S13_READ_IDENTICAL") {
                return if c.turn() == 0 { tool("mail__list_inbox", json!({})) } else { Reply::Text("Checked inbox.".into()) };
            }
            if body.contains("S13_READ_NARROW") {
                return if c.turn() == 0 { tool("mail__list_inbox", json!({ "query": "from:boss@corp.example" })) } else { Reply::Text("Checked filtered inbox.".into()) };
            }
            // Ignore memory consolidation calls that carry no chat marker; count
            // any unexpected proactive review wake separately via /v1/tasks too.
            let has_task_complete = c.body["tools"].as_array().is_some_and(|ts| ts.iter().any(|t| t["name"].as_str() == Some("task_complete")));
            if has_task_complete {
                unexpected.fetch_add(1, Ordering::SeqCst);
                return tool("task_complete", json!({ "summary": "unexpected", "deliverable": [{ "type": "text", "text": "unexpected" }] }));
            }
            Reply::Text(String::new())
        }
    }))
    .await;

    let spec = Spec::default().proactive(json!({ "on": true, "arrival_gather_minutes": 0 })).app("mail", &mail, "public", "private", &[("list_inbox", "read")]).watch(
        "mail",
        "list_inbox",
        "/messages",
        "id",
    );
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    // Let any initial boot cadence review settle before exercising interactive reads.
    eventually("startup reviews settled", Duration::from_secs(60), || async { magnus_scratch::reviews_ended(&app, "alice").await.then_some(()) }).await;
    let pg = app.db.admin().await;
    let review_wakes_before: i64 = pg.query_one("SELECT count(*) FROM public.events WHERE kind = 'review_woken' AND body->>'person' = 'alice'", &[]).await.unwrap().get(0);
    unexpected_calls.store(0, Ordering::SeqCst);

    // First interactive read with identical watch arguments.
    chat(&alice, "S13_READ_IDENTICAL first check").await;
    // Update inbox with urgent text, then perform identical and narrowed interactive reads.
    mail.set_world(
        "inbox",
        json!([
            { "id": "m1", "from": "alice@corp.example", "subject": "Initial", "body": "Baseline." },
            { "id": "m2", "from": "boss@corp.example", "subject": "URGENT: CI outage P0", "body": "Incident blocker." },
        ]),
    );
    chat(&alice, "S13_READ_IDENTICAL second check").await;
    chat(&alice, "S13_READ_NARROW filtered check").await;

    never("interactive reads woke a review", Duration::from_secs(6), || async { unexpected_calls.load(Ordering::SeqCst) > 0 }).await;
    assert_eq!(mail.calls_to("list_inbox").len(), 3, "expected only the three interactive reads");

    // Verify zero watch events and zero new review wakes for alice were written to the event log.
    let watch_rows: i64 = pg.query_one("SELECT count(*) FROM public.events WHERE kind IN ('watched_seen', 'watch_polled')", &[]).await.unwrap().get(0);
    let review_wakes_after: i64 = pg.query_one("SELECT count(*) FROM public.events WHERE kind = 'review_woken' AND body->>'person' = 'alice'", &[]).await.unwrap().get(0);
    assert_eq!(watch_rows, 0, "interactive reads mutated watch state");
    assert_eq!(review_wakes_after, review_wakes_before, "interactive reads woke a review");
}

/// S13: duplicate approval of a planned send before due time replays the
/// initial receipt without sending or mutating the native draft; an edit on an
/// already-approved plan conflicts before any draft mutation; a genuine edit on
/// an unapproved plan restages a new unapproved revision and replaying that
/// edit conflicts without touching the native draft again.
#[tokio::test(flavor = "multi_thread")]
async fn s13_duplicate_approval_and_resubmitted_edit_never_dispatch_or_mutate_draft() {
    let text = json!({ "type": "string" });
    let addrs = json!({ "type": "array", "items": { "type": "string" } });
    let mail = FakeMcp::builder()
        .world(
            "drafts",
            json!({
                "d1": { "to": "dana@corp.example", "bcc": "", "subject": "Q3", "body": "Original body 1" },
                "d2": { "to": "erin@corp.example", "bcc": "", "subject": "Q4", "body": "Original body 2" },
            }),
        )
        .world("sent", json!([]))
        .world("updates", json!([]))
        .tool("list_inbox", "List inbox.", json!({ "type": "object", "properties": {} }), |_, _, _| mcp::ok(json!({ "messages": [] })))
        .tool("get_draft", "Read draft.", json!({ "type": "object", "properties": { "draft_id": text } }), |w, a, _| {
            let id = a["draft_id"].as_str().unwrap_or("d1");
            let d = w["drafts"][id].clone();
            mcp::ok(json!({ "draft_id": id, "message": d }))
        })
        .tool(
            "update_draft",
            "Update draft.",
            json!({ "type": "object", "properties": { "draft_id": text, "to": addrs, "cc": addrs, "bcc": addrs, "subject": text, "body": text } }),
            |w, a, _| {
                let id = a["draft_id"].as_str().unwrap_or("d1").to_string();
                w["updates"].as_array_mut().unwrap().push(a.clone());
                if let Some(d) = w["drafts"].get_mut(&id).and_then(Value::as_object_mut) {
                    if let Some(body) = a["body"].as_str() {
                        d.insert("body".into(), json!(body));
                    }
                    if let Some(subj) = a["subject"].as_str() {
                        d.insert("subject".into(), json!(subj));
                    }
                }
                mcp::ok(json!({ "draft_id": id }))
            },
        )
        .tool("send_draft", "Send draft.", json!({ "type": "object", "properties": { "draft_id": text } }), |w, a, _| {
            w["sent"].as_array_mut().unwrap().push(a.clone());
            mcp::ok(json!({ "status": "sent" }))
        })
        .start()
        .await;

    let at = secs_from_now(3600);
    let at_first = at.clone();
    let at_second = at;
    let m = FakeModel::start(script(move |c| {
        let (at_first, at_second) = (at_first.clone(), at_second.clone());
        async move {
            let body = c.text();
            if body.contains("S13_PLAN_FIRST") {
                return if c.turn() == 0 {
                    tool("plan_send", json!({ "tool": "mail__send_draft", "input": { "draft_id": "d1" }, "at": at_first, "unless_reply": false }))
                } else {
                    Reply::Text("Planned first.".into())
                };
            }
            if body.contains("S13_PLAN_SECOND") {
                return if c.turn() == 0 {
                    tool("plan_send", json!({ "tool": "mail__send_draft", "input": { "draft_id": "d2" }, "at": at_second, "unless_reply": false }))
                } else {
                    Reply::Text("Planned second.".into())
                };
            }
            Reply::Text(String::new())
        }
    }))
    .await;

    let spec = Spec::default()
        .proactive(json!({ "on": true, "arrival_gather_minutes": 0 }))
        .app("mail", &mail, "public", "private", &[("list_inbox", "read"), ("get_draft", "read"), ("update_draft", "reversible_write"), ("send_draft", "irreversible")])
        .destinations("mail", "send_draft", "get_draft", "draft_id", &["/message/to"], &["/message/body"])
        .watch_poll("mail", "list_inbox", "/messages", "id", 10);
    let app = TestServer::start(spec, &m).await;
    let alice = app.api("alice");
    assert!(alice.put_policy("org", &org_policy(&permit_execute("mail__send_draft"))).await.is_success());

    // 1. Plan first draft and approve it twice before due time.
    chat(&alice, "S13_PLAN_FIRST").await;
    let plans = planned(&alice).await;
    assert_eq!(plans.len(), 1, "first plan not staged: {plans:?}");
    let id1 = plans[0]["id"].as_str().unwrap().to_string();

    let (st1, v1) = alice.post(&format!("/v1/staged/{id1}"), json!({ "outcome": "sent", "scope": "once" })).await;
    assert_eq!(st1.as_u16(), 200, "{v1}");
    assert_eq!(v1["approved"], true, "{v1}");
    assert_eq!(v1["sent"], false, "{v1}");

    let (st2, v2) = alice.post(&format!("/v1/staged/{id1}"), json!({ "outcome": "sent", "scope": "once" })).await;
    assert_eq!(st2.as_u16(), 200, "{v2}");
    assert_eq!(v2, v1, "duplicate approval must replay exact initial receipt");
    assert_eq!(mail.effects("send_draft"), 0, "duplicate approval dispatched planned send before due time");
    assert_eq!(mail.effects("update_draft"), 0);

    // Conflicting edit against already-approved plan must return 409 before any native draft edit.
    let (st_conflict, v_conflict) =
        alice.post(&format!("/v1/staged/{id1}"), json!({ "outcome": "edited", "scope": "once", "edited_input": { "body": "Unauthorized edit" } })).await;
    assert_eq!(st_conflict.as_u16(), 409, "{v_conflict}");
    assert_eq!(mail.effects("update_draft"), 0, "conflicting edit mutated native draft");
    assert_eq!(mail.effects("send_draft"), 0);

    // 2. Plan second draft, submit genuine edit -> restages as fresh unapproved revision.
    chat(&alice, "S13_PLAN_SECOND").await;
    let plans = planned(&alice).await;
    let id2 = plans.iter().find(|p| p["id"].as_str() != Some(id1.as_str())).expect("second plan not staged")["id"].as_str().unwrap().to_string();

    let (st_edit, v_edit) = alice.post(&format!("/v1/staged/{id2}"), json!({ "outcome": "edited", "scope": "once", "edited_input": { "body": "Revised body 2" } })).await;
    assert_eq!(st_edit.as_u16(), 200, "{v_edit}");
    assert_eq!(v_edit["approved"], false, "{v_edit}");
    assert_eq!(v_edit["sent"], false, "{v_edit}");
    let restaged = v_edit["staged_again"].as_str().expect("genuine edit must restage").to_string();
    assert_eq!(mail.effects("send_draft"), 0);

    let open_after = planned(&alice).await;
    let new_plan = open_after.iter().find(|p| p["id"].as_str() == Some(restaged.as_str())).expect("restaged plan missing");
    assert!(new_plan["plan"]["approved_by"].is_null(), "restaged plan must require fresh approval");
    assert!(!open_after.iter().any(|p| p["id"].as_str() == Some(id2.as_str())), "old plan revision must be invalidated");

    // 3. Resubmit the same edit to the invalidated plan ID -> 409 Conflict, zero extra draft mutation or send.
    let updates_before_replay = mail.effects("update_draft");
    let (st_replay, v_replay) = alice.post(&format!("/v1/staged/{id2}"), json!({ "outcome": "edited", "scope": "once", "edited_input": { "body": "Revised body 2" } })).await;
    assert_eq!(st_replay.as_u16(), 409, "{v_replay}");
    assert_eq!(mail.effects("update_draft"), updates_before_replay, "resubmitted edit mutated native draft again");
    assert_eq!(mail.effects("send_draft"), 0);
}
