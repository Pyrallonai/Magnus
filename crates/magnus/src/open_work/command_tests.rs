//! Tests for Change 2 (R04–R06): continuing work command handler, model
//! `work` and `attention` capabilities, owner-only controls, revision &
//! command idempotency, reassignment isolation, and concrete blocker projection.

use super::*;
use crate::boundary::{Action, Issuer};
use crate::events::Ev;
use axum::body::Body;
use axum::http::{Method, Request};
use serde_json::json;
use tower::ServiceExt;

async fn setup_run(srv: &crate::admin_app::tests::Server, person: &str, task: &str, run: &str) {
    let cfg = json!({
        "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 1024,
        "budget": { "max_usd": 2.0, "max_actions": 5, "max_model_calls": 5 },
        "verifier": false, "instructions": "", "harness": ""
    });
    let ev: Ev = serde_json::from_value(json!({
        "kind": "task_created", "task": task, "run": run, "person": person, "text": "handle this", "config": cfg
    }))
    .unwrap();
    srv.k.emit(&format!("person:{person}"), ev).await.unwrap();
}

#[tokio::test]
async fn r04_r05_work_and_attention_capabilities_enforce_ownership_explicit_id_and_event_only_waits() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    setup_run(&srv, "mo", "t1", "r1").await;

    // 1. Model creates continuing work via `work`.
    let create = Action {
        run: "r1".into(),
        call_id: "c1".into(),
        step_id: "s0.0".into(),
        tool: "work".into(),
        input: json!({ "action": "create", "what": "Track vendor quote" }),
        issuer: Issuer::Model,
    };
    let (_, is_err, data) = srv.k.work_tool(&create, "k_create").await.unwrap();
    assert!(!is_err);
    let data = data.unwrap();
    let wid = data["id"].as_str().unwrap().to_string();
    assert_eq!(data["revision"], 1);
    assert_eq!(data["status"], "active");

    // 2. Model cannot mutate existing work without explicit target id (no thread-singleton inference).
    let no_id = Action {
        run: "r1".into(),
        call_id: "c2".into(),
        step_id: "s0.1".into(),
        tool: "work".into(),
        input: json!({ "action": "amend", "what": "Updated quote" }),
        issuer: Issuer::Model,
    };
    let (_, is_err, _) = srv.k.work_tool(&no_id, "k_noid").await.unwrap();
    assert!(is_err, "mutating work without explicit id must fail");

    // 3. Model cannot invoke owner-only operations or write status/owner fields.
    for forbidden in ["pause", "resume", "cancel", "take_over", "reassign", "delete", "handed_back", "needs_you"] {
        let act = Action {
            run: "r1".into(),
            call_id: format!("cf_{forbidden}"),
            step_id: "s0.2".into(),
            tool: "work".into(),
            input: json!({ "action": forbidden, "id": wid }),
            issuer: Issuer::Model,
        };
        let (_, is_err, _) = srv.k.work_tool(&act, &format!("kf_{forbidden}")).await.unwrap();
        assert!(is_err, "model must be rejected for owner-only op {forbidden}");
    }
    let status_write = Action {
        run: "r1".into(),
        call_id: "cf_stat".into(),
        step_id: "s0.3".into(),
        tool: "work".into(),
        input: json!({ "action": "amend", "id": wid, "what": "x", "status": "handed_back" }),
        issuer: Issuer::Model,
    };
    assert!(srv.k.work_tool(&status_write, "kf_stat").await.unwrap().1);

    // 4. Event-only attention wait succeeds WITHOUT `by` and WITHOUT `then`.
    let wait_ev = Action {
        run: "r1".into(),
        call_id: "c3".into(),
        step_id: "s0.4".into(),
        tool: "attention".into(),
        input: json!({ "action": "register", "work_id": wid, "source": { "app": "gmail", "thread": "th_vendor" } }),
        issuer: Issuer::Model,
    };
    let (_, is_err, wdata) = srv.k.attention_tool(&wait_ev, "k_wait1").await.unwrap();
    assert!(!is_err, "event-only wait without by/then must succeed");
    let wait_id = wdata.unwrap()["wait_id"].as_str().unwrap().to_string();
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().status), Status::Waiting);
    assert!(srv.k.read(|s| s.attention.wait(&wait_id).is_some_and(|w| w.active && w.due_at.is_none())));

    // 5. Partial blocker keeps item Active (not NeedsYou); full blocker derives NeedsYou.
    srv.k
        .bind_work_blocker(crate::open_work::WorkBlockerSpec {
            person: "mo",
            run_id: "r1",
            work_id: &wid,
            request_id: "item_partial",
            operation_id: Some("op_a".into()),
            kind: "question",
            summary: "Pick option",
            blocks_all_branches: false,
        })
        .await
        .unwrap();
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().status), Status::Active, "partial blocker must keep item active");

    srv.k
        .bind_work_blocker(crate::open_work::WorkBlockerSpec {
            person: "mo",
            run_id: "r1",
            work_id: &wid,
            request_id: "item_all",
            operation_id: Some("op_b".into()),
            kind: "question",
            summary: "Need approval",
            blocks_all_branches: true,
        })
        .await
        .unwrap();
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().status), Status::NeedsYou, "full blocker derives needs_you");

    // Clearing the bound blocker restores Waiting (since wait_id is still active).
    let clear = srv.k.read(|s| Kernel::clear_work_blocker_event(s, "mo", &wid, "item_all")).unwrap();
    srv.k.emit(&clear.0, clear.1).await.unwrap();
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().status), Status::Waiting);
}

#[tokio::test]
async fn r04_r05_http_patch_idempotency_conflict_404_and_take_over_cancel_waits() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    setup_run(&srv, "mo", "t2", "r2").await;
    let create = Action {
        run: "r2".into(),
        call_id: "c1".into(),
        step_id: "s0.0".into(),
        tool: "work".into(),
        input: json!({ "action": "create", "what": "Prepare filing" }),
        issuer: Issuer::Model,
    };
    let wid = srv.k.work_tool(&create, "k_http").await.unwrap().2.unwrap()["id"].as_str().unwrap().to_string();

    let mo = srv.token("mo").await;
    let sam = srv.token("sam").await;
    let app = router().with_state(srv.k.clone());

    let get_req =
        |tok: &str| Request::builder().method(Method::GET).uri(format!("/v1/open-work/{wid}")).header("authorization", format!("Bearer {tok}")).body(Body::empty()).unwrap();
    let patch_req = |tok: &str, body: Value| {
        Request::builder()
            .method(Method::PATCH)
            .uri(format!("/v1/open-work/{wid}"))
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // GET /v1/open-work/{id} returns revision & allowed_actions for owner.
    assert_eq!(app.clone().oneshot(get_req(&mo)).await.unwrap().status(), StatusCode::OK);
    // Non-owner gets 404.
    assert_eq!(app.clone().oneshot(get_req(&sam)).await.unwrap().status(), StatusCode::NOT_FOUND);

    // PATCH pause with command_id + expected_revision=1 commits revision 2.
    let body = json!({ "command_id": "cmd_pause_1", "expected_revision": 1, "operation": "pause" });
    assert_eq!(app.clone().oneshot(patch_req(&mo, body.clone())).await.unwrap().status(), StatusCode::OK);

    // Identical replay returns 200 with prior receipt without advancing revision.
    assert_eq!(app.clone().oneshot(patch_req(&mo, body)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().revision), 2);

    // Reusing command_id with changed payload returns 409 Conflict.
    let bad_reuse = json!({ "command_id": "cmd_pause_1", "expected_revision": 1, "operation": "cancel" });
    assert_eq!(app.clone().oneshot(patch_req(&mo, bad_reuse)).await.unwrap().status(), StatusCode::CONFLICT);

    // Stale expected_revision returns 409 Conflict.
    let stale = json!({ "command_id": "cmd_stale", "expected_revision": 1, "operation": "resume" });
    assert_eq!(app.clone().oneshot(patch_req(&mo, stale)).await.unwrap().status(), StatusCode::CONFLICT);

    // Owner take_over succeeds at revision 2 without extra confirmation.
    let takeover = json!({ "command_id": "cmd_takeover", "expected_revision": 2, "operation": "take_over" });
    assert_eq!(app.oneshot(patch_req(&mo, takeover)).await.unwrap().status(), StatusCode::OK);
    let item = srv.k.read(|s| s.open_work.get(&wid).cloned()).unwrap();
    assert_eq!(item.status, Status::Done);
    assert_eq!(item.owner_control.as_deref(), Some("taken_over"));
}

#[tokio::test]
async fn set_waiting_and_amend_record_seqs_for_stripped_content_recall() {
    let srv = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
    setup_run(&srv, "mo", "t3", "r3").await;
    let create = Action {
        run: "r3".into(),
        call_id: "c1".into(),
        step_id: "s0.0".into(),
        tool: "work".into(),
        input: json!({ "action": "create", "what": "Initial title" }),
        issuer: Issuer::Model,
    };
    let wid = srv.k.work_tool(&create, "k_seq1").await.unwrap().2.unwrap()["id"].as_str().unwrap().to_string();

    let amend = Action {
        run: "r3".into(),
        call_id: "c2".into(),
        step_id: "s0.1".into(),
        tool: "work".into(),
        input: json!({ "action": "amend", "id": wid, "what": "Amended title" }),
        issuer: Issuer::Model,
    };
    let (_, failed, _) = srv.k.work_tool(&amend, "k_seq2").await.unwrap();
    assert!(!failed);

    let wait = Action {
        run: "r3".into(),
        call_id: "c3".into(),
        step_id: "s0.2".into(),
        tool: "attention".into(),
        input: json!({ "action": "register", "work_id": wid, "source": { "app": "mail", "from": "dana@corp.example" } }),
        issuer: Issuer::Model,
    };
    let (_, failed, _) = srv.k.attention_tool(&wait, "k_seq3").await.unwrap();
    assert!(!failed);

    let item = srv.k.read(|s| s.open_work.get(&wid).cloned()).unwrap();
    let words = srv.k.open_work_words("mo", std::slice::from_ref(&item)).await.unwrap();
    let w = words.get(&wid).expect("words recalled");
    assert_eq!(w.what, "Amended title", "amended what must survive stripped content");
    assert_eq!(w.waiting_from, "dana@corp.example", "waiting_from must survive stripped content");
}

#[tokio::test]
async fn paused_work_suppresses_wakes_and_reassign_blocker_note_closed_delete_behave_correctly() {
    let srv = crate::admin_app::tests::server_with("[proactive]\non = true\n", |_| axum::Router::new()).await;
    setup_run(&srv, "mo", "t_b356", "r_b356").await;
    let mo = srv.token("mo").await;
    let sam = srv.token("sam").await;
    let app = router().with_state(srv.k.clone());

    // 1. Create work item and register a due + reply wait.
    let create = Action {
        run: "r_b356".into(),
        call_id: "c1".into(),
        step_id: "s0.0".into(),
        tool: "work".into(),
        input: json!({ "action": "create", "what": "Follow up with vendor" }),
        issuer: Issuer::Model,
    };
    let wid = srv.k.work_tool(&create, "k_b356_1").await.unwrap().2.unwrap()["id"].as_str().unwrap().to_string();
    let past_due = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
    let wait = Action {
        run: "r_b356".into(),
        call_id: "c2".into(),
        step_id: "s0.1".into(),
        tool: "attention".into(),
        input: json!({ "action": "register", "work_id": wid, "by": past_due, "source": { "app": "gmail", "from": "vendor@corp.example" } }),
        issuer: Issuer::Model,
    };
    let (_, failed, _) = srv.k.attention_tool(&wait, "k_b356_2").await.unwrap();
    assert!(!failed);

    // 2. Blocker 3: Pause item via PATCH -> neither due_to_wake nor open_work_replies matches while paused.
    let cur_rev = srv.k.read(|s| s.open_work.get(&wid).unwrap().revision);
    let patch = |tok: &str, body: Value| {
        Request::builder()
            .method(Method::PATCH)
            .uri(format!("/v1/open-work/{wid}"))
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let resp = app.clone().oneshot(patch(&mo, json!({ "command_id": "c_pause", "expected_revision": cur_rev, "operation": "pause" }))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let now = chrono::Utc::now();
    assert!(srv.k.read(|s| crate::open_work::due_to_wake(s, "mo", crate::cadence::Zone::Server, now)).is_none(), "paused item must not be due_to_wake");
    let news = vec![("m1".into(), json!({ "from": "vendor@corp.example", "subject": "Re: quote" }))];
    assert!(srv.k.open_work_replies("mo", "gmail", &news, Some(now)).await.unwrap().is_empty(), "paused item must not match open_work_replies");

    // Resume -> due_to_wake and open_work_replies match again.
    let resp = app.clone().oneshot(patch(&mo, json!({ "command_id": "c_resume", "expected_revision": cur_rev + 1, "operation": "resume" }))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let after_resume = chrono::Utc::now();
    assert_eq!(srv.k.read(|s| crate::open_work::due_to_wake(s, "mo", crate::cadence::Zone::Server, after_resume)).as_deref(), Some(wid.as_str()));
    assert_eq!(srv.k.open_work_replies("mo", "gmail", &news, Some(after_resume)).await.unwrap().len(), 1);

    // 3. Blocker 5a + Minor Note 1: bind_work_blocker stores summary in content (empty in State) and GET /v1/open-work/{id} recalls it + note.
    srv.k
        .bind_work_blocker(crate::open_work::WorkBlockerSpec {
            person: "mo",
            work_id: &wid,
            run_id: "r_b356",
            request_id: "req_b5",
            operation_id: Some("op_b5".into()),
            kind: "question",
            summary: "Confirm vendor PO limit",
            blocks_all_branches: true,
        })
        .await
        .unwrap();
    assert!(srv.k.read(|s| s.open_work.get(&wid).unwrap().blocker.as_ref().unwrap().summary.is_empty()), "State must not retain raw blocker_summary");
    let rev_after_blocker = srv.k.read(|s| s.open_work.get(&wid).unwrap().revision);
    let resp = app
        .clone()
        .oneshot(patch(&mo, json!({ "command_id": "c_note", "expected_revision": rev_after_blocker, "operation": "amend", "note": "Keep budget under 5k" })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let get_one =
        |tok: &str| Request::builder().method(Method::GET).uri(format!("/v1/open-work/{wid}")).header("authorization", format!("Bearer {tok}")).body(Body::empty()).unwrap();
    let g = app.clone().oneshot(get_one(&mo)).await.unwrap();
    assert_eq!(g.status(), StatusCode::OK);
    let gv: Value = serde_json::from_slice(&axum::body::to_bytes(g.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(gv["blocker"]["summary"].as_str(), Some("Confirm vendor PO limit"), "blocker summary must be recalled from owner content");
    assert_eq!(gv["note"].as_str(), Some("Keep budget under 5k"), "amended note must be recalled in item_view");

    // 4. Blocker 5b: Reassign to sam -> sam can read handoff what + note under RLS, and old mo seqs are not carried over.
    let rev_before_reassign = srv.k.read(|s| s.open_work.get(&wid).unwrap().revision);
    let resp = app
        .clone()
        .oneshot(patch(
            &mo,
            json!({
                "command_id": "c_reassign",
                "expected_revision": rev_before_reassign,
                "operation": "reassign",
                "to_person": "sam",
                "what": "Sam takes vendor follow-up",
                "note": "Handoff from Mo"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().seqs.len()), 1, "reassign must drop old owner's private seqs");
    let g_sam = app.clone().oneshot(get_one(&sam)).await.unwrap();
    assert_eq!(g_sam.status(), StatusCode::OK);
    let g_sam_v: Value = serde_json::from_slice(&axum::body::to_bytes(g_sam.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(g_sam_v["what"].as_str(), Some("Sam takes vendor follow-up"), "new owner must recall handoff what under RLS");
    assert_eq!(g_sam_v["note"].as_str(), Some("Handoff from Mo"), "new owner must recall handoff note under RLS");

    // 5. Blocker 6a: Cancel closes the item; subsequent PATCH on Done item must be rejected (400) and leave status Done.
    let rev_sam = srv.k.read(|s| s.open_work.get(&wid).unwrap().revision);
    let resp = app.clone().oneshot(patch(&sam, json!({ "command_id": "c_cancel", "expected_revision": rev_sam, "operation": "cancel" }))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp_closed = app.clone().oneshot(patch(&sam, json!({ "command_id": "c_after_close", "expected_revision": rev_sam + 1, "operation": "pause" }))).await.unwrap();
    assert_eq!(resp_closed.status(), StatusCode::BAD_REQUEST, "PATCH on closed item must be rejected");
    assert_eq!(srv.k.read(|s| s.open_work.get(&wid).unwrap().status), Status::Done);

    // 6. Blocker 6b: DELETE with command_id is idempotent on identical retry and 409 on mismatched digest.
    let del =
        |q: &str| Request::builder().method(Method::DELETE).uri(format!("/v1/open-work/{wid}?{q}")).header("authorization", format!("Bearer {sam}")).body(Body::empty()).unwrap();
    assert_eq!(app.clone().oneshot(del("command_id=del_1")).await.unwrap().status(), StatusCode::OK);
    assert_eq!(app.clone().oneshot(del("command_id=del_1")).await.unwrap().status(), StatusCode::OK, "identical DELETE retry must replay 200 OK");
    assert_eq!(
        app.oneshot(del("command_id=del_1&expected_revision=999")).await.unwrap().status(),
        StatusCode::CONFLICT,
        "DELETE command_id reuse with changed parameters must return 409 Conflict"
    );
}
