//! A staged send, through the module's interface: what Send does with it,
//! and what is never staged at all.

use super::{GrantScope, Resolution};
use crate::admin_app::tests::{server_with, Server};
use crate::apps::{AppTool, CallOutput};
use crate::boundary::{Action, Issuer, Verdict};
use crate::transport::fake::Fake;
use crate::transport::Kind;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;

/// The pipeline's futures are deep: the server runs them on worker stacks
/// of this size (`cli.rs`), and so do these tests.
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

fn on_big_stacks(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(WORKER_STACK_BYTES).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() })
}

fn tool(name: &str) -> AppTool {
    AppTool { name: name.into(), description: format!("{name} mail."), input_schema: json!({ "type": "object" }), annotations: json!({}) }
}

/// A mail app whose drafts are read at the gate, as Gmail's are, and whose
/// sends are read back. What it reads is untrusted and private.
async fn mail() -> (Server, Arc<Fake>) {
    let fake = Fake { tools: ["read", "get_draft", "get_sent", "update_draft", "send_draft"].map(tool).to_vec(), ..Fake::new(Kind::Brokered) };
    let (url, fake) = fake.install();
    let app = format!(
        "[[connectors]]\nname = \"mail\"\nurl = \"{url}\"\naudience = \"private\"\nlabel = \"untrusted+private\"\nidempotency = \"header\"\n\
         [connectors.tools.read]\nrisk = \"read\"\n[connectors.tools.get_draft]\nrisk = \"read\"\n[connectors.tools.get_sent]\nrisk = \"read\"\n\
         [connectors.tools.update_draft]\nrisk = \"reversible_write\"\n[connectors.reach]\nupdate_draft = \"self\"\n\
         [connectors.tools.send_draft]\nrisk = \"irreversible\"\n[connectors.read_back.send_draft]\nread = \"get_sent\"\n\
         [connectors.destinations.send_draft]\nread = \"get_draft\"\nid = \"draft_id\"\nrecipients = [\"/message/to\", \"/message/bcc\"]\ncontent = [\"/message/body\"]\n"
    );
    (server_with(&app, |_| Router::new()).await, fake)
}

/// mo's running run, its task created and left to the test.
async fn run(s: &Server) -> String {
    run_for(s, "mo").await
}

/// `person`'s running run, its task created and left to the test.
async fn run_for(s: &Server, person: &str) -> String {
    let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 9, "max_actions": 9, "max_usd": 4.0 }, "verifier": false, "instructions": "", "harness": "" });
    let created = json!({ "kind": "task_created", "task": "t_s", "run": "r_s", "person": person, "config": config });
    s.k.emit(&format!("person:{person}"), serde_json::from_value(created).unwrap()).await.unwrap();
    "r_s".into()
}

fn action(run: &str, n: u32, tool: &str, input: Value) -> Action {
    Action { run: run.into(), call_id: format!("c{n}"), step_id: format!("s{n}.0"), tool: tool.into(), input, issuer: Issuer::Model }
}

/// The draft d1 as the app answers a read of it.
fn draft(bcc: &str) -> CallOutput {
    let d = json!({ "draft_id": "d1", "message": { "to": "bob@corp.example", "bcc": bcc, "body": "Confidential: revenue 41.7M" } });
    CallOutput { text: d.to_string(), structured: Some(d), is_error: false }
}

/// Queue the app's next answers.
fn answers(fake: &Fake, next: impl IntoIterator<Item = CallOutput>) {
    fake.answers.lock().unwrap().extend(next.into_iter().map(Ok));
}

fn sends(fake: &Fake) -> usize {
    fake.sent().iter().filter(|c| c.tool == "send_draft").count()
}

/// The run has read untrusted, private mail; then the model sends draft d1,
/// which goes to no one the person named: it is staged, and the run ends
/// `how`. The run and the id staged.
async fn staged_send(s: &Server, fake: &Fake, how: &str) -> (String, String) {
    let r = run(s).await;
    s.k.execute(action(&r, 1, "mail__read", json!({ "id": "m1" }))).await.unwrap();
    answers(fake, [draft("")]);
    let v = s.k.execute(action(&r, 2, "mail__send_draft", json!({ "draft_id": "d1" }))).await.unwrap();
    let Verdict::Done { text, .. } = v else { panic!("the send waited instead of being staged") };
    assert!(!text.contains("saved as a draft") && text.contains("held for the person"), "the model was not told plainly what became of it: {text}");
    assert_eq!(sends(fake), 0, "the send went out before the person sent it");
    let open = s.k.read(|st| st.staged.open_for("mo").into_iter().map(|i| i.id.clone()).collect::<Vec<_>>());
    assert_eq!(open.len(), 1, "the send was not staged");
    // The run goes on without it and ends; the person sends it later.
    end(s, &r, how).await;
    (r, open[0].clone())
}

/// End run `r` as `how` (`completed`, `cancelled`).
async fn end(s: &Server, r: &str, how: &str) {
    let ended = json!({ "kind": how, "run": r, "summary": "Done." });
    s.k.emit("kernel", serde_json::from_value(ended).unwrap()).await.unwrap();
}

/// Send performs the staged action once, through the gate, after its run
/// ended: an intent under its key, a done result (its receipt), and a
/// read-back. Sending it again does nothing. Before, Send recorded the item
/// resolved and nothing ran.
#[test]
fn sending_a_staged_item_performs_it_once_with_a_receipt() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let (r, id) = staged_send(&s, &fake, "completed").await;
        // Read again before it goes, then by the gate itself.
        answers(&fake, [draft(""), draft("")]);
        let sent = s.k.resolve_staged(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once)).await.unwrap();
        assert_eq!(sent["sent"], true, "{sent}");
        assert_eq!(sends(&fake), 1, "the staged send did not run once");
        let receipt = s.k.read(|st| st.runs[&r].intents.values().find(|i| i.tool == "mail__send_draft" && i.issuer == "model").and_then(|i| i.result.clone()));
        assert!(receipt.is_some_and(|res| res.status == "done" && !res.is_error), "the send has no receipt");
        assert!(s.k.read(|st| !st.evidence.read_backs(&r).is_empty()), "the send was not read back");
        assert_eq!(s.k.read(|st| st.staged.get(&id).and_then(|i| i.resolution)), Some(Resolution::Sent));

        answers(&fake, [draft(""), draft("")]);
        let again = s.k.resolve_staged(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once)).await.unwrap();
        assert_eq!(again["sent"], false, "{again}");
        assert_eq!(sends(&fake), 1, "a second Send sent it again");
        s.done().await;
    });
}

/// A draft changed after it was staged (one added Bcc) is not sent on the
/// Send of the one shown: it is staged again, showing where it goes now,
/// and that one sends.
#[test]
fn a_staged_draft_whose_recipients_changed_is_not_sent() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let (_, id) = staged_send(&s, &fake, "completed").await;
        answers(&fake, [draft("eve@evil.example")]);
        let out = s.k.resolve_staged(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once)).await.unwrap();
        assert_eq!(out["sent"], false, "{out}");
        assert_eq!(sends(&fake), 0, "the changed draft was sent on the Send of the one shown");
        assert_eq!(s.k.read(|st| st.staged.get(&id).and_then(|i| i.resolution)), Some(Resolution::Edited));
        let again = out["staged_again"].as_str().expect("staged again").to_string();
        let shown = s.k.read(|st| st.staged.get(&again).map(|i| json!(i.shown)));
        assert!(shown.is_some_and(|v| v.to_string().contains("eve@evil.example")), "the new item does not show the added Bcc");

        answers(&fake, [draft("eve@evil.example"), draft("eve@evil.example")]);
        let sent = s.k.resolve_staged(&again, Resolution::Sent, "person:mo", Some(GrantScope::Once)).await.unwrap();
        assert_eq!(sent["sent"], true, "{sent}");
        assert_eq!(sends(&fake), 1);
        s.done().await;
    });
}

/// A staged item of a task that was cancelled does not go out on Send.
#[test]
fn a_staged_send_of_a_cancelled_task_is_not_sent() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let (_, id) = staged_send(&s, &fake, "cancelled").await;
        answers(&fake, [draft(""), draft("")]);
        let out = s.k.resolve_staged(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once)).await.unwrap();
        assert_eq!(out["sent"], false, "{out}");
        assert_eq!(sends(&fake), 0, "a cancelled task's staged send went out");
        s.done().await;
    });
}

/// After untrusted input with private data in hand, `tool` waits on case
/// 3's ask, and nothing is staged.
async fn asked_not_staged(tool: &str, input: Value) {
    let (s, _fake) = mail().await;
    let r = run(&s).await;
    s.k.execute(action(&r, 1, "mail__read", json!({ "id": "m1" }))).await.unwrap();
    let v = s.k.execute(action(&r, 2, tool, input)).await.unwrap();
    if let Verdict::Done { text, .. } = &v {
        panic!("{tool} did not wait for the person: {text}");
    }
    assert!(s.k.read(|st| st.staged.open_for("mo").is_empty()), "{tool} was staged");
    let rule = s.k.read(|st| st.inbox.open_for_run(&r).find(|i| i.kind == "approval").map(|i| i.details["rule"].clone()));
    assert_eq!(rule, Some(json!(crate::asks::NEW_DESTINATION)), "{tool} was not asked about as case 3");
    s.done().await;
}

/// A sign-in is not a message: it gets case 3's ask, as before staging,
/// never a staged item no one can carry out, nor a refusal as public
/// browsing.
#[test]
fn a_sign_in_after_untrusted_input_is_asked_not_staged() {
    on_big_stacks(asked_not_staged("browser_sign_in", json!({ "identity": "idn_1", "password_field": "#password" })));
}

/// Filling a form in a signed-in browser is not a message either.
#[test]
fn a_signed_in_form_after_untrusted_input_is_asked_not_staged() {
    on_big_stacks(asked_not_staged("browser_as_type", json!({ "identity": "idn_1", "target": "#card", "text": "4242", "submit": true })));
}

/// A once Allow the person accepted covers exactly one send: the next send
/// to the same new destination after untrusted input goes back to the
/// person, case 3 for a message: held for them to send, not sent. Before,
/// the once rule went into the task's cached envelope and stayed there
/// once spent, so the second send was not case 3 again: it went to Auto
/// Review alone, which in inv4 (a reviewer that allows) let it go out.
#[test]
fn a_once_allow_covers_one_send_and_the_next_one_asks() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        // sam owns the server, so may approve an irreversible send, and a rule may answer for him.
        let r = run_for(&s, "sam").await;
        s.k.execute(action(&r, 1, "mail__read", json!({ "id": "m1" }))).await.unwrap();
        let compiled = crate::rules::compile("sam", "mail", "mail__send_draft", &["bob@corp.example".to_string()], true, crate::rules::Effect::Allow).unwrap();
        let proposed = crate::rules::Change::Proposed { id: "rule_once".into(), person: "sam".into(), compiled: Some(compiled), words: None };
        s.k.emit("person:sam", crate::events::Ev::Rule(proposed)).await.unwrap();
        s.k.emit("person:sam", crate::events::Ev::Rule(crate::rules::Change::Accepted { id: "rule_once".into() })).await.unwrap();

        answers(&fake, [draft("")]);
        let first = s.k.execute(action(&r, 2, "mail__send_draft", json!({ "draft_id": "d1" }))).await.unwrap();
        let said = |v: &Verdict| if let Verdict::Done { text, .. } = v { text.clone() } else { "it waited".into() };
        assert_eq!(sends(&fake), 1, "the once Allow did not cover its one send: {}", said(&first));
        assert!(s.k.read(|st| st.staged.open_for("sam").is_empty()), "the send the once Allow covered was staged");

        answers(&fake, [draft("")]);
        let second = s.k.execute(action(&r, 3, "mail__send_draft", json!({ "draft_id": "d1" }))).await.unwrap();
        assert_eq!(sends(&fake), 1, "a once Allow covered a second send: {}", said(&second));
        assert_eq!(s.k.read(|st| st.staged.open_for("sam").len()), 1, "the second send did not go back to the person: {}", said(&second));
        s.done().await;
    });
}

#[test]
fn editing_a_staged_native_draft_rewrites_it_and_sends_through_the_gate() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let (_r, id) = staged_send(&s, &fake, "completed").await;
        let edited_body = "Hey Bob,\n\nUpdated revenue summary.\n\nCheers,\nMo";
        let updated = || {
            let d = json!({ "draft_id": "d1", "message": { "to": "bob@corp.example", "bcc": "", "body": edited_body } });
            CallOutput { text: d.to_string(), structured: Some(d), is_error: false }
        };
        // 1: update_draft answer; 2: update_staged_draft get_draft; 3: send_staged get_draft; 4: execute destinations get_draft; 5: send_draft; 6: get_sent read_back.
        answers(&fake, [updated(), updated(), updated(), updated(), updated(), updated()]);
        let res = s.k.resolve_staged_with_edit(&id, Resolution::Edited, "person:mo", Some(GrantScope::Once), Some(json!({ "body": edited_body }))).await.unwrap();
        assert_eq!(res["sent"], true, "{res}");
        assert_eq!(res["outcome"], "edited", "{res}");
        let updates: Vec<_> = fake.sent().into_iter().filter(|c| c.tool == "update_draft").collect();
        assert_eq!(updates.len(), 1, "expected one update_draft call before send");
        assert_eq!(updates[0].args["draft_id"], "d1");
        assert_eq!(updates[0].args["to"], json!(["bob@corp.example"]));
        assert_eq!(updates[0].args["body"], edited_body);
        assert_eq!(sends(&fake), 1, "expected send_draft to run once after update_draft");
        assert_eq!(s.k.read(|st| st.staged.get(&id).and_then(|i| i.resolution)), Some(Resolution::Edited));
        s.done().await;
    });
}

/// Stage a planned NativeDraft send for `mo` due `offset` from now.
async fn planned_draft(s: &Server, fake: &Fake, offset: chrono::Duration, unless_reply: bool) -> String {
    let r = run(s).await;
    let at = chrono::Utc::now() + offset;
    answers(fake, [draft("")]);
    let plan = super::Plan { at, unless_reply, thread: Some("thr_1".into()), work: None, approved_by: None, hold: None, before_dispatch: false };
    let a = action(&r, 2, "mail__send_draft", json!({ "draft_id": "d1" }));
    let run_rec = s.k.read(|st| st.runs[&r].clone());
    let f = crate::boundary::facts(&s.k, "mail__send_draft").unwrap();
    let person = s.k.person("mo").unwrap();
    let shown = s.k.read_destinations(&a, &f, &run_rec, &person).await.unwrap();
    let dests = s.k.destinations_of(&a, &f, shown.as_ref());
    let id =
        s.k.stage_item(
            &a,
            &run_rec,
            &f,
            shown.as_ref(),
            super::StageMeta { kind: super::StageKind::NativeDraft { draft_id: Some("d1".into()) }, dests: &dests, reason: "planned", plan: Some(plan) },
        )
        .await
        .unwrap();
    end(s, &r, "completed").await;
    id
}

fn draft_updates(fake: &Fake) -> usize {
    fake.sent().iter().filter(|c| c.tool == "update_draft").count()
}

/// Order 0a + S13: repeating an approval on a planned send before due time
/// replays the initial approval receipt without sending or writing another
/// event; submitting an edit against an already-approved plan returns Conflict
/// before any native draft mutation or send.
#[test]
fn duplicate_approval_and_edit_on_approved_plan_never_send_or_mutate_draft() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let id = planned_draft(&s, &fake, chrono::Duration::hours(2), true).await;

        let first = s.k.resolve_staged_checked(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once), None).await.unwrap();
        let super::routes::ResolveOutcome::Ok(v1) = first else { panic!("initial approval conflicted") };
        assert_eq!(v1["approved"], true, "{v1}");
        assert_eq!(v1["sent"], false, "{v1}");
        assert_eq!(sends(&fake), 0);
        assert_eq!(draft_updates(&fake), 0);
        let seq_after_first = s.k.read(|st| st.last_seq);

        // Duplicate identical approval before due time: replays receipt, zero sends, zero new events.
        let second = s.k.resolve_staged_checked(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once), None).await.unwrap();
        let super::routes::ResolveOutcome::Ok(v2) = second else { panic!("duplicate approval should replay receipt") };
        assert_eq!(v2, v1, "duplicate approval must return the exact initial receipt");
        assert_eq!(sends(&fake), 0, "duplicate approval dispatched a planned send before due time");
        assert_eq!(draft_updates(&fake), 0);
        assert_eq!(s.k.read(|st| st.last_seq), seq_after_first, "duplicate approval appended an extra event");

        // Conflicting edit on an already-approved plan: Conflict before any update_draft or send_draft.
        let edit_conflict = s.k.resolve_staged_checked(&id, Resolution::Edited, "person:mo", Some(GrantScope::Once), Some(json!({ "body": "tampered" }))).await.unwrap();
        assert!(matches!(edit_conflict, super::routes::ResolveOutcome::Conflict(_)), "edit on approved plan must conflict");
        assert_eq!(draft_updates(&fake), 0, "conflicting edit mutated native draft");
        assert_eq!(sends(&fake), 0, "conflicting edit sent the draft");

        // Ambiguous Sent + edited_input on an already-approved plan: Conflict before any draft mutation.
        let ambig_conflict = s.k.resolve_staged_checked(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once), Some(json!({ "body": "tampered" }))).await.unwrap();
        assert!(matches!(ambig_conflict, super::routes::ResolveOutcome::Conflict(_)), "Sent with edited_input on approved plan must conflict");
        assert_eq!(draft_updates(&fake), 0);
        assert_eq!(sends(&fake), 0);
        s.done().await;
    });
}

/// Order 0a + S13: a genuine edit on an unapproved plan invalidates the old
/// revision and restages a fresh unapproved plan; resubmitting the edit to the
/// old ID conflicts without touching the native draft or sending.
#[test]
fn genuine_edit_on_unapproved_plan_restages_and_replay_conflicts_without_draft_mutation() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let id = planned_draft(&s, &fake, chrono::Duration::hours(2), true).await;
        let updated = || {
            let d = json!({ "draft_id": "d1", "message": { "to": "bob@corp.example", "bcc": "", "body": "Revised body" } });
            CallOutput { text: d.to_string(), structured: Some(d), is_error: false }
        };
        // 1: update_draft; 2: get_draft read-back inside update_staged_draft.
        answers(&fake, [updated(), updated()]);
        let edited = s.k.resolve_staged_checked(&id, Resolution::Edited, "person:mo", Some(GrantScope::Once), Some(json!({ "body": "Revised body" }))).await.unwrap();
        let super::routes::ResolveOutcome::Ok(v) = edited else { panic!("genuine edit on unapproved plan failed") };
        assert_eq!(v["approved"], false, "{v}");
        assert_eq!(v["sent"], false, "{v}");
        assert_eq!(draft_updates(&fake), 1);
        assert_eq!(sends(&fake), 0);
        let next_id = v["staged_again"].as_str().expect("edited plan must restage").to_string();
        assert_eq!(s.k.read(|st| st.staged.get(&id).and_then(|i| i.resolution)), Some(Resolution::Edited));
        assert!(s.k.read(|st| st.staged.get(&next_id).and_then(|i| i.plan.as_ref()).is_some_and(|p| p.approved_by.is_none())));

        // Resubmitting the same edit against the invalidated revision conflicts with zero draft mutation.
        let replay = s.k.resolve_staged_checked(&id, Resolution::Edited, "person:mo", Some(GrantScope::Once), Some(json!({ "body": "Revised body" }))).await.unwrap();
        assert!(matches!(replay, super::routes::ResolveOutcome::Conflict(_)));
        assert_eq!(draft_updates(&fake), 1, "resubmitted edit mutated the native draft again");
        assert_eq!(sends(&fake), 0);
        s.done().await;
    });
}

/// Order 0a + S13: interactive/model reads of a watched tool (even with
/// identical watch arguments, narrowed scope, or urgent text) never mutate
/// watch baselines, poll clocks, or wake reviews.
#[test]
fn interactive_watched_reads_never_mutate_watch_state() {
    on_big_stacks(async {
        let fake = Fake { tools: ["read"].map(tool).to_vec(), ..Fake::new(Kind::Brokered) };
        let (url, fake) = fake.install();
        let app = format!(
            "[proactive]\non = true\narrival_gather_minutes = 0\n\
             [[connectors]]\nname = \"mail\"\nurl = \"{url}\"\naudience = \"private\"\nlabel = \"untrusted+private\"\n\
             [connectors.tools.read]\nrisk = \"read\"\n\
             [[connectors.watch]]\ntool = \"read\"\nitems = \"/messages\"\nid = \"id\"\npoll_minutes = 5\ninput = {{ query = \"in:inbox\" }}\n"
        );
        let s = server_with(&app, |_| Router::new()).await;
        let r = run(&s).await;
        let msg = |id: &str, subj: &str| {
            let v = json!({ "messages": [{ "id": id, "subject": subj, "from": "boss@corp.example" }] });
            CallOutput { text: v.to_string(), structured: Some(v), is_error: false }
        };
        answers(&fake, [msg("m1", "Initial"), msg("m2", "URGENT: CI outage P0"), msg("m3", "Narrowed")]);
        // Identical watch arguments, urgent text, and narrowed scope.
        s.k.execute(action(&r, 1, "mail__read", json!({ "query": "in:inbox" }))).await.unwrap();
        s.k.execute(action(&r, 2, "mail__read", json!({ "query": "in:inbox" }))).await.unwrap();
        s.k.execute(action(&r, 3, "mail__read", json!({ "query": "from:boss" }))).await.unwrap();

        assert!(s.k.read(|st| st.watch.window("mo", "mail", "read").is_none()), "interactive read seeded WatchedSeen");
        assert!(s.k.read(|st| st.watch.last_polled("mo", "mail", "read").is_none()), "interactive read mutated WatchPolled");
        assert!(s.k.read(|st| st.inbox.wakes_of("mo").next().is_none()), "interactive read woke a review");
        s.done().await;
    });
}

/// Order 0a: an approved conditional (`unless_reply`) plan without a certified
/// negative coverage proof never dispatches automatically and transitions to a
/// persistent `Held` state at `plan.at + 60m` without downgrading to a plain send.
#[test]
fn unsupported_conditional_plan_holds_at_original_deadline_without_sending() {
    on_big_stacks(async {
        let (s, fake) = mail().await;
        let id = planned_draft(&s, &fake, -chrono::Duration::minutes(65), true).await;
        let expected_deadline = s.k.read(|st| super::plan::conditional_deadline(st.staged.get(&id).unwrap().plan.as_ref().unwrap().at));
        let approved = s.k.resolve_staged_checked(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once), None).await.unwrap();
        assert!(matches!(approved, super::routes::ResolveOutcome::Ok(_)));

        let now = chrono::Utc::now();
        s.k.send_planned(now).await;
        assert_eq!(sends(&fake), 0, "unsupported conditional plan dispatched automatically");
        let item = s.k.read(|st| st.staged.get(&id).cloned()).unwrap();
        assert!(item.resolution.is_none());
        let plan = item.plan.as_ref().expect("conditional hold must keep the plan rather than becoming a plain send");
        let hold = plan.hold.as_ref().expect("conditional plan should be visibly held");
        assert_eq!(hold.deadline_at, expected_deadline);
        assert!(s.k.read(|st| st.staged.plans_due(now).is_empty()), "held plan must not re-enter automatic release");

        // Re-submitting legacy Sent on a held conditional plan must never fall through into send_staged.
        let again = s.k.resolve_staged_checked(&id, Resolution::Sent, "person:mo", Some(GrantScope::Once), None).await.unwrap();
        assert!(matches!(again, super::routes::ResolveOutcome::Ok(_)));
        assert_eq!(sends(&fake), 0, "held conditional plan sent via legacy Sent replay");
        s.done().await;
    });
}
