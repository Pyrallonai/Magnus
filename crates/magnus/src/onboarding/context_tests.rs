//! What the onboarding gathers (decisions/2026-11-29-onboarding-gathers-context.md),
//! against a kernel booted on a fresh database: the scheduling preference
//! and its line in a run; About you as facts and a note, edited in place;
//! the company's context, an admin's to write and in everyone's runs; and
//! what discovery proposes for them, from stated profile fields, mail,
//! events and work apps, Google's and Microsoft's alike.

use super::discovery_ids;
use super::noticed_tests::{boot, idle, read_mail};
use crate::admin_app::guard::mark;
use crate::admin_app::tests::Server;
use crate::tools_core::tests::{act, idle_run};
use serde_json::{json, Value};

/// The kernel's futures are deep: the server runs them on worker threads
/// of this size (`cli.rs`), and so do these tests.
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn on_big_stacks(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(WORKER_STACK_BYTES).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() })
}

/// An app of the server's named `name`, with `tools` it reads.
pub(super) async fn app(s: &Server, name: &str, tools: &[&str]) {
    let tools: serde_json::Map<String, Value> = tools.iter().map(|t| (t.to_string(), json!({ "risk": "read" }))).collect();
    let c = json!({ "name": name, "url": format!("https://{name}.example/mcp"), "audience": "internal", "label": "private", "tools": tools });
    s.k.emit("admin:root", serde_json::from_value(json!({ "kind": "connector_added", "connector": c })).unwrap()).await.unwrap();
}

/// `person`'s discovery, idle.
pub(super) async fn discovery_of(s: &Server, person: &str) -> String {
    let o = crate::start::Given { ids: Some(discovery_ids(person)), ..Default::default() };
    let (_, run) = s.k.start(crate::start::Start::new(person, crate::run::DISCOVERY_INSTRUCTION, crate::start::Origin::Background).given(o)).await.unwrap();
    idle(s, &run).await;
    run
}

/// The run read `result` with `tool`, in call `call`.
pub(super) async fn read_as(s: &Server, run: &str, call: &str, tool: &str, result: Value) {
    let intent = json!({ "kind": "intent", "run": run, "call_id": call, "step_id": call, "key": call, "tool": tool, "input": {}, "issuer": "model" });
    let res = json!({ "kind": "tool_result", "run": run, "call_id": call, "key": call, "status": "done", "text": result.to_string(), "is_error": false, "label": { "untrusted": true, "private": true } });
    for e in [intent, res] {
        s.k.emit("kernel", serde_json::from_value(e).unwrap()).await.unwrap();
    }
}

/// A session that has just confirmed its password, for an admin change.
pub(super) async fn stepped(s: &Server, id: &str) -> String {
    let t = s.token(id).await;
    mark(&t, chrono::Utc::now());
    t
}

/// The full context (static system prefix + typed scoped data blocks) of `run_id`.
async fn run_context(s: &Server, run_id: &str) -> String {
    let r = s.k.read(|st| st.runs[run_id].clone());
    let (sys, msgs, _, _) = s.k.context_with(&r).await.unwrap();
    let msg_text: String = msgs
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            magnus_adapter_proto::Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{sys}\n{msg_text}")
}

/// The full context (static system prefix + typed scoped data blocks) of a new run of mo's.
async fn mos_context(s: &Server) -> String {
    let run = idle_run(s).await;
    run_context(s, &run).await
}

pub(super) fn profile(tool: &str, field: &str, quote: &str) -> Value {
    json!({ "profile": tool, "field": field, "quote": quote })
}

pub(super) fn mail(handle: &str, quote: &str) -> Value {
    json!({ "handle": handle, "quote": quote })
}

fn lunch() -> Value {
    json!({ "lunch": { "rule": "never", "start": "12:00", "end": "13:00" }, "video": "zoom" })
}

/// `PUT /v1/preferences` takes a typed scheduling value and refuses a wrong
/// one with its reason; once set, with working hours, every run of the
/// person's carries the short line, and none before.
#[test]
fn the_scheduling_preference_is_checked_and_reaches_every_run() {
    on_big_stacks(async {
        let s = boot().await;
        assert!(!mos_context(&s).await.contains("How Mo works"), "a line with nothing set");
        let mo = s.token("mo").await;
        let put = |b: Value| {
            let (s, mo) = (&s, mo.clone());
            async move { s.call(&mo, reqwest::Method::PUT, "/v1/preferences", Some(b)).await }
        };
        let (status, got) = put(json!({ "working_hours": { "start": "08:30", "end": "16:30" }, "scheduling": lunch() })).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["scheduling"], lunch());
        let (status, got) = put(json!({ "scheduling": { "lunch": { "rule": "never", "start": "13:00", "end": "12:00" } } })).await;
        assert!(status == 400 && got["error"].as_str().unwrap_or_default().contains("ends before it starts"), "{status} {got}");
        let (status, _) = put(json!({ "scheduling": { "video": "skype" } })).await;
        assert_eq!(status, 400);
        let (status, _) = put(json!({ "scheduling": { "buffer_minutes": crate::scheduling::MAX_MEETING_BUFFER_MINUTES + 1 } })).await;
        assert_eq!(status, 400);
        let context = mos_context(&s).await;
        assert!(
            context.contains("How Mo works: working hours 08:30–16:30; lunch 12:00–13:00 (never book); video calls on Zoom."),
            "the run does not carry how mo works: {}",
            &context[context.len().saturating_sub(600)..]
        );
        let (status, got) = put(json!({ "scheduling": null })).await;
        assert_eq!((status, got["scheduling"].clone()), (200, Value::Null), "scheduling could not be cleared");
        s.done().await;
    });
}

/// The person's facts, as (topic, fact), sorted.
async fn facts(s: &Server, token: &str) -> Vec<(String, String)> {
    let (_, list) = s.get(token, "/v1/memory").await;
    let mut f: Vec<(String, String)> =
        list["memory"].as_array().unwrap().iter().map(|m| (m["topic"].as_str().unwrap_or_default().to_string(), m["fact"].as_str().unwrap().to_string())).collect();
    f.sort();
    f
}

/// About you is saved as the person's own facts and one note. Saving a
/// field again replaces its fact, never adds one; the same answer changes
/// nothing; an answer too long or too many priorities is refused with what
/// to do; and the facts reach their runs.
#[test]
fn about_you_is_facts_and_a_note_edited_in_place() {
    on_big_stacks(async {
        let s = boot().await;
        let mo = s.token("mo").await;
        let put = |b: Value| {
            let (s, mo) = (&s, mo.clone());
            async move { s.call(&mo, reqwest::Method::PUT, "/v1/onboarding/about", Some(b)).await }
        };
        let work = "Short replies. Draft mail for me to send; never send to customers without asking.";
        let (status, got) = put(json!({
            "role": "Head of purchasing at Acme",
            "looks_after": "Supplier contracts and purchase orders over 5k",
            "priorities": ["Cut freight costs", "Close the Brio deal", " "],
            "deals_with": "Acme's buyers, Brio and our forwarders",
            "work_with": work
        }))
        .await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(
            got,
            json!({ "role": "Head of purchasing at Acme", "looks_after": "Supplier contracts and purchase orders over 5k", "priorities": ["Cut freight costs", "Close the Brio deal"], "deals_with": "Acme's buyers, Brio and our forwarders", "work_with": work })
        );
        let first = facts(&s, &mo).await;
        assert_eq!(
            first,
            vec![
                ("contact".to_string(), "I deal with most: Acme's buyers, Brio and our forwarders".to_string()),
                ("priority".into(), "A priority now: Close the Brio deal".into()),
                ("priority".into(), "A priority now: Cut freight costs".into()),
                ("responsibility".into(), "I look after: Supplier contracts and purchase orders over 5k".into()),
                ("role".into(), "My role: Head of purchasing at Acme".into()),
            ]
        );
        assert_eq!(s.k.relationship("mo").await.unwrap().0, vec![format!("How to work with me: {work}")]);
        // Edited: the role is replaced, not added to; the same answers again change nothing.
        let (status, _) =
            put(json!({ "role": "Head of purchasing at Acme Group", "looks_after": "Supplier contracts and purchase orders over 5k", "work_with": "Short replies." })).await;
        assert_eq!(status, 200);
        let edited = facts(&s, &mo).await;
        assert_eq!(edited.iter().filter(|(t, _)| t == "role").collect::<Vec<_>>(), vec![&("role".to_string(), "My role: Head of purchasing at Acme Group".to_string())]);
        assert_eq!(edited.len(), 5, "editing added a fact: {edited:?}");
        let (_, list) = s.get(&mo, "/v1/memory").await;
        let ids: Vec<Value> = list["memory"].as_array().unwrap().iter().map(|m| m["id"].clone()).collect();
        put(json!({ "role": "Head of purchasing at Acme Group" })).await;
        let (_, again) = s.get(&mo, "/v1/memory").await;
        assert_eq!(again["memory"].as_array().unwrap().iter().map(|m| m["id"].clone()).collect::<Vec<_>>(), ids, "the same answer was written again");
        assert_eq!(s.k.relationship("mo").await.unwrap().0, vec!["How to work with me: Short replies.".to_string()], "the note was added to, not changed");
        // Refused, with what to do.
        let (status, got) = put(json!({ "priorities": ["a", "b", "c", "d"] })).await;
        assert!(status == 400 && got["error"].as_str().unwrap_or_default().contains("at most 3"), "{status} {got}");
        let (status, got) = put(json!({ "role": "x".repeat(crate::memory_index::MAX_MEMORY_FACT_CHARS) })).await;
        assert!(status == 400 && got["error"].as_str().unwrap_or_default().contains("Shorten it"), "{status} {got}");
        let (status, _) = put(json!({ "favourite_colour": "blue" })).await;
        assert_eq!(status, 400);
        // Their runs carry them; a cleared field is gone.
        let context = mos_context(&s).await;
        assert!(context.contains("My role: Head of purchasing at Acme Group") && context.contains("How to work with me: Short replies."), "a run lacks About you");
        let (_, got) = put(json!({ "role": "" })).await;
        assert_eq!(got["role"], "");
        assert!(facts(&s, &mo).await.iter().all(|(t, _)| t != "role"));
        s.done().await;
    });
}

/// The company's context: an owner or admin writes it, stepped up as for
/// any admin change; a member may not. Written, it is no longer asked for,
/// everyone reads it, and it enters a member's runs started after it, not
/// one started before.
#[test]
fn the_company_context_is_an_admins_and_in_everyones_runs() {
    on_big_stacks(async {
        let s = boot().await;
        let (mo, ana) = (s.token("mo").await, s.token("ana").await);
        let (_, got) = s.get(&ana, "/v1/onboarding").await;
        assert_eq!(got["company_due"], true, "an admin was not asked for the company");
        let (_, got) = s.get(&mo, "/v1/onboarding").await;
        assert_eq!(got["company_due"], false, "a member was asked for the company");
        let body = json!({ "name": "Acme GmbH", "does": "Industrial valves for breweries", "who": "Ana: invoices and payments; Lee: purchasing" });
        let (status, _) = s.call(&mo, reqwest::Method::PUT, "/v1/onboarding/company", Some(body.clone())).await;
        assert_eq!(status, 403, "a member wrote the company's context");
        let (status, got) = s.call(&ana, reqwest::Method::PUT, "/v1/onboarding/company", Some(body.clone())).await;
        assert_eq!((status, got["error"].clone()), (403, json!("step_up")), "an admin change went without a step-up");
        let before = idle_run(&s).await;
        let (status, got) = s.call(&stepped(&s, "ana").await, reqwest::Method::PUT, "/v1/onboarding/company", Some(body)).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["name"], "Acme GmbH");
        assert_eq!(got["website"], "");
        let (_, got) = s.get(&ana, "/v1/onboarding").await;
        assert_eq!(got["company_due"], false);
        let (_, got) = s.get(&mo, "/v1/onboarding/company").await;
        assert_eq!(got["does"], "Industrial valves for breweries", "a member cannot read what enters their runs");
        let context = mos_context(&s).await;
        assert!(
            context.contains("# The company you work in")
                && context.contains("- Name: Acme GmbH")
                && context.contains("- Who handles what: Ana: invoices and payments; Lee: purchasing"),
            "a member's run lacks the company"
        );
        assert!(!run_context(&s, &before).await.contains("Acme GmbH"), "a run started before it was written carries it");
        // A bundle document, checked and versioned as one.
        let doc = s.k.read(|st| st.library.bundle().get(super::COMPANY_PATH).cloned()).expect("no bundle document");
        assert_eq!((doc.scope.as_str(), doc.writer.as_deref()), ("org", Some("ana")));
        assert!(s.k.bundle_visible("mo", &doc));
        s.done().await;
    });
}

/// A profile or settings field stands as one source, quoted as it is, in
/// Outlook's profile and Gmail's alike; a value not in the field, a field of
/// a read that is no profile, and a profile not read are refused.
#[test]
fn a_stated_field_is_one_source_in_outlook_and_gmail() {
    on_big_stacks(async {
        let s = boot().await;
        app(&s, "microsoft", &["get_profile", "list_messages"]).await;
        app(&s, "google", &["get_profile"]).await;
        let run = discovery_of(&s, "mo").await;
        read_as(&s, &run, "p1", "microsoft__get_profile", json!({ "name": "Mo Lind", "email": "mo@acme.example", "job_title": "Head of Purchasing", "company": "Acme GmbH", "department": "Purchasing", "manager": null, "direct_reports": [], "time_zone": "W. Europe Standard Time", "working_hours": null, "notes": [] })).await;
        read_as(&s, &run, "p2", "microsoft__list_messages", json!({ "value": [{ "id": "o1", "job_title": "Head of Purchasing" }] })).await;
        let role = |sources: Vec<Value>| json!({ "kind": "role", "statement": "Mo is Head of Purchasing.", "sources": sources });
        let (text, is_error) = act(&s, &run, 0, "notice_fact", role(vec![profile("microsoft__get_profile", "job_title", "Chief Buyer")])).await;
        assert!(is_error && text.contains("not in the field job_title"), "{text}");
        let (text, is_error) = act(&s, &run, 1, "notice_fact", role(vec![profile("microsoft__list_messages", "job_title", "Head of Purchasing")])).await;
        assert!(is_error && text.contains("not a stated field"), "{text}");
        let (text, is_error) = act(&s, &run, 2, "notice_fact", role(vec![profile("google__get_profile", "title", "Head of Purchasing")])).await;
        assert!(is_error && text.contains("did not read"), "{text}");
        let (text, is_error) = act(&s, &run, 3, "notice_fact", role(vec![profile("microsoft__get_profile", "job_title", "Head of Purchasing")])).await;
        assert!(!is_error, "Outlook's stated title was refused: {text}");
        // Gmail's profile and signature, wrapped as text as the app sends it.
        let me = json!({ "name": "Mo Lind", "email": "mo@acme.example", "organizations": [{ "name": "Acme GmbH", "title": "Head of Purchasing", "department": "Purchasing" }], "phones": [], "locale": "de", "signature": "Mo Lind | Head of Purchasing | Acme GmbH | +49 30 1234" });
        read_as(&s, &run, "p3", "google__get_profile", json!([{ "type": "text", "text": me.to_string() }])).await;
        let sig = json!({ "kind": "contact", "statement": "Mo signs mail with a Berlin phone number.", "sources": [profile("google__get_profile", "signature", "+49 30 1234")] });
        let (text, is_error) = act(&s, &run, 4, "notice_fact", sig).await;
        assert!(!is_error, "Gmail's signature was refused: {text}");
        let n: Vec<_> = s.k.read(|st| st.onboarding.noticed_of("mo").cloned().collect());
        assert_eq!(n.iter().map(|x| x.sources[0].handle.clone()).collect::<Vec<_>>(), vec!["microsoft__get_profile#job_title", "google__get_profile#signature"]);
        s.done().await;
    });
}

/// A work app that is no mail or calendar is a source as mail is: two of
/// the person's Asana tasks, by their gid, show a priority.
#[test]
fn a_work_apps_items_are_sources() {
    on_big_stacks(async {
        let s = boot().await;
        app(&s, "asana", &["get_my_tasks"]).await;
        let run = discovery_of(&s, "mo").await;
        read_as(
            &s,
            &run,
            "a1",
            "asana__get_my_tasks",
            json!({ "data": [{ "gid": "t1", "name": "Cut freight costs by 10%" }, { "gid": "t2", "name": "Freight tender: cut costs with two forwarders" }] }),
        )
        .await;
        let p = json!({ "kind": "priority", "statement": "Mo is working on cutting freight costs.", "sources": [mail("t1", "Cut freight costs"), mail("t2", "cut costs with two forwarders")] });
        let (text, is_error) = act(&s, &run, 0, "notice_fact", p).await;
        assert!(!is_error, "{text}");
        let n = s.k.read(|st| st.onboarding.noticed_of("mo").next().cloned().unwrap());
        assert!(n.sources[0].label.ends_with(": Cut freight costs by 10%"), "{:?}", n.sources[0].label);
        s.done().await;
    });
}

/// The company's kinds are proposed to an owner or admin alone, and kept
/// into the company's context through its own route, not into memory.
#[test]
fn company_proposals_are_an_admins_and_kept_into_the_company() {
    on_big_stacks(async {
        let s = boot().await;
        let name = |sources: Vec<Value>| json!({ "kind": "company_name", "statement": "Acme GmbH", "sources": sources });
        let mine = discovery_of(&s, "mo").await;
        read_mail(&s, &mine).await;
        let (text, is_error) = act(&s, &mine, 0, "notice_fact", name(vec![mail("m1", "supplier quotes every Monday"), mail("m2", "the supplier quotes")])).await;
        assert!(is_error && text.contains("owner or admin"), "a member was proposed the company: {text}");
        let (_, got) = s.get(&s.token("mo").await, "/v1/memory/noticed").await;
        assert_eq!(got, json!({ "noticed": [] }));
        let run = discovery_of(&s, "ana").await;
        read_as(
            &s,
            &run,
            "r1",
            "mail__search",
            json!({ "messages": [{ "id": "a1", "body": "Best, Ana\nAcme GmbH, Berlin" }, { "id": "a2", "body": "Ana Diaz | Finance | Acme GmbH" }] }),
        )
        .await;
        let (text, is_error) = act(&s, &run, 0, "notice_fact", name(vec![mail("a1", "Acme GmbH, Berlin"), mail("a2", "Finance | Acme GmbH")])).await;
        assert!(!is_error, "{text}");
        let ana = stepped(&s, "ana").await;
        let (_, got) = s.get(&ana, "/v1/memory/noticed").await;
        let id = got["noticed"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(got["noticed"][0]["kind"], "company_name");
        let (status, _) = s.post(&ana, &format!("/v1/memory/noticed/{id}/keep"), json!({})).await;
        assert_eq!(status, 400, "a company proposal went into memory");
        let (status, got) = s.call(&ana, reqwest::Method::PUT, "/v1/onboarding/company", Some(json!({ "name": "Acme GmbH", "kept": [id] }))).await;
        assert_eq!((status, got["name"].clone()), (200, json!("Acme GmbH")));
        let (_, got) = s.get(&ana, "/v1/memory/noticed").await;
        assert_eq!(got, json!({ "noticed": [] }), "the kept proposal is still open");
        let (_, got) = s.get(&ana, "/v1/memory").await;
        assert_eq!(got["memory"], json!([]), "the company became an admin's memory");
        s.done().await;
    });
}

/// How the person works is proposed as typed values: from Outlook's
/// profile's working_hours, one stated field; from Google Calendar, two events. One
/// event, no source and a wrong shape are refused. Keep writes the
/// preferences, as proposed or as edited, and the run line follows.
#[test]
fn a_schedule_is_proposed_from_outlook_or_google_and_kept_into_preferences() {
    on_big_stacks(async {
        let s = boot().await;
        app(&s, "microsoft", &["get_profile"]).await;
        app(&s, "google", &["list_events"]).await;
        let run = discovery_of(&s, "mo").await;
        let settings = json!({ "name": "Mo Lind", "job_title": "Head of Purchasing", "time_zone": "Europe/Berlin", "working_hours": { "days": ["monday", "tuesday"], "start": "08:30:00.0000000", "end": "16:30:00.0000000", "time_zone": "Europe/Berlin" } });
        read_as(&s, &run, "o1", "microsoft__get_profile", settings).await;
        let events = json!({ "items": [{ "id": "e1", "summary": "Lunch", "description": "Lunch 12:00-13:00, no meetings please" }, { "id": "e2", "summary": "Lunch", "description": "Lunch 12:00-13:00, no meetings please" }] });
        read_as(&s, &run, "g1", "google__list_events", events).await;
        let hours = json!({ "timezone": "Europe/Berlin", "working_hours": { "start": "08:30", "end": "16:30" } });
        let with = |mut v: Value, sources: Vec<Value>| {
            v["sources"] = json!(sources);
            v
        };
        let (text, is_error) = act(&s, &run, 0, "notice_schedule", with(hours.clone(), vec![])).await;
        assert!(is_error && text.contains("at least 2 sources"), "{text}");
        let (text, is_error) = act(&s, &run, 1, "notice_schedule", with(json!({ "scheduling": lunch() }), vec![mail("e1", "Lunch 12:00-13:00")])).await;
        assert!(is_error && text.contains("at least 2 sources"), "one event: {text}");
        let (text, is_error) =
            act(&s, &run, 2, "notice_schedule", with(json!({ "scheduling": { "buffer_minutes": 999 } }), vec![mail("e1", "Lunch 12:00-13:00"), mail("e2", "Lunch 12:00-13:00")]))
                .await;
        assert!(is_error && text.contains("at most"), "{text}");
        let (text, is_error) = act(&s, &run, 3, "notice_schedule", with(hours, vec![profile("microsoft__get_profile", "working_hours", "08:30:00")])).await;
        assert!(!is_error, "Outlook's working hours were refused: {text}");
        let (text, is_error) =
            act(&s, &run, 4, "notice_schedule", with(json!({ "scheduling": lunch() }), vec![mail("e1", "Lunch 12:00-13:00"), mail("e2", "Lunch 12:00-13:00")])).await;
        assert!(!is_error, "Google Calendar's lunch was refused: {text}");
        let mo = s.token("mo").await;
        let (_, got) = s.get(&mo, "/v1/memory/noticed").await;
        let list = got["noticed"].as_array().unwrap().clone();
        assert_eq!(list.len(), 2, "{got}");
        let (lunch_id, hours_id) = (list[0]["id"].as_str().unwrap().to_string(), list[1]["id"].as_str().unwrap().to_string());
        assert_eq!((list[1]["kind"].clone(), list[1]["statement"].clone()), (json!("schedule"), json!("Works 08:30–16:30, Europe/Berlin")));
        assert_eq!(list[1]["prefs"]["working_hours"], json!({ "start": "08:30", "end": "16:30" }));
        // Keep as proposed.
        let (status, got) = s.post(&mo, &format!("/v1/memory/noticed/{hours_id}/keep"), json!({})).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!((got["prefs"]["timezone"].clone(), got["prefs"]["working_hours"]["start"].clone()), (json!("Europe/Berlin"), json!("08:30")));
        let (status, _) = s.post(&mo, &format!("/v1/memory/noticed/{hours_id}/keep"), json!({})).await;
        assert_eq!(status, 409);
        // Edited first: a wrong shape is refused, the person's values are kept.
        let (status, _) = s.post(&mo, &format!("/v1/memory/noticed/{lunch_id}/keep"), json!({ "prefs": { "scheduling": { "video": "skype" } } })).await;
        assert_eq!(status, 400);
        let edited = json!({ "scheduling": { "lunch": { "rule": "avoid", "start": "12:30", "end": "13:15" } } });
        let (status, got) = s.post(&mo, &format!("/v1/memory/noticed/{lunch_id}/keep"), json!({ "prefs": edited })).await;
        assert_eq!(status, 200, "{got}");
        let (_, prefs) = s.get(&mo, "/v1/preferences").await;
        assert_eq!(prefs["scheduling"], edited["scheduling"]);
        assert!(
            mos_context(&s).await.contains("How Mo works: working hours 08:30–16:30; lunch 12:30–13:15 (book only if nothing else works)."),
            "the run does not follow the kept schedule"
        );
        // Only discovery proposes a schedule.
        let mine = idle_run(&s).await;
        let (text, is_error) = act(&s, &mine, 0, "notice_schedule", json!({ "timezone": "UTC", "sources": [] })).await;
        assert!(is_error && text.contains("only for"), "{text}");
        s.done().await;
    });
}

/// Keep with the person's own words: an edited fact is kept as they wrote
/// it, and a kept role replaces the role before.
#[test]
fn an_edited_fact_is_kept_in_the_persons_words_and_a_role_replaces_the_last() {
    on_big_stacks(async {
        let s = boot().await;
        app(&s, "microsoft", &["get_profile"]).await;
        let mo = s.token("mo").await;
        s.call(&mo, reqwest::Method::PUT, "/v1/onboarding/about", Some(json!({ "role": "Buyer" }))).await;
        let run = discovery_of(&s, "mo").await;
        read_as(&s, &run, "p1", "microsoft__get_profile", json!({ "job_title": "Head of Purchasing" })).await;
        let role = json!({ "kind": "role", "statement": "Mo is Head of Purchasing.", "sources": [profile("microsoft__get_profile", "job_title", "Head of Purchasing")] });
        let (text, is_error) = act(&s, &run, 0, "notice_fact", role).await;
        assert!(!is_error, "{text}");
        let id = s.k.read(|st| st.onboarding.noticed_of("mo").next().unwrap().id.clone());
        let (status, got) = s.post(&mo, &format!("/v1/memory/noticed/{id}/keep"), json!({ "text": "Head of Purchasing for the Berlin plant" })).await;
        assert_eq!((status, got["fact"]["fact"].clone(), got["fact"]["by"].clone()), (200, json!("Head of Purchasing for the Berlin plant"), json!("person")));
        let (_, about) = s.get(&mo, "/v1/onboarding/about").await;
        assert_eq!(about["role"], "Head of Purchasing for the Berlin plant", "the kept role sits beside the typed one: {about}");
        s.done().await;
    });
}

/// `sales` defaults to `admins` visibility: members do not see it in
/// `GET /v1/onboarding/company`, their run prompt, `bundle_read`, or
/// `bundle_search` until an admin sets `sales_visibility` to `everyone`;
/// and no run may overwrite `COMPANY_PATH` directly via `bundle_write`.
#[test]
fn company_sales_defaults_to_admins_only_across_routes_prompts_and_bundle_until_opened() {
    on_big_stacks(async {
        let s = boot().await;
        let (mo, ana) = (s.token("mo").await, s.token("ana").await);
        let body = json!({
            "name": "Acme GmbH",
            "does": "Industrial valves",
            "sales": "1,400 orders a month, €280k revenue"
        });
        let (status, got) = s.call(&stepped(&s, "ana").await, reqwest::Method::PUT, "/v1/onboarding/company", Some(body)).await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["sales_visibility"], "admins");
        assert_eq!(got["sales"], "1,400 orders a month, €280k revenue");

        // Member reads company without sales; admin reads sales.
        let (_, mo_got) = s.get(&mo, "/v1/onboarding/company").await;
        assert_eq!(mo_got["name"], "Acme GmbH");
        assert_eq!(mo_got["sales"], "", "member saw admins-only sales on GET /v1/onboarding/company: {mo_got}");
        let (_, ana_got) = s.get(&ana, "/v1/onboarding/company").await;
        assert_eq!(ana_got["sales"], "1,400 orders a month, €280k revenue");

        // Member's run prompt omits sales; admin's run prompt includes sales.
        let mo_ctx = mos_context(&s).await;
        assert!(mo_ctx.contains("- Name: Acme GmbH") && !mo_ctx.contains("280k"), "member run prompt leaked sales: {mo_ctx}");
        let (_, ana_run) = s.k.start(crate::start::Start::new("ana", "plan quarter", crate::start::Origin::Request { by: "ana".into() })).await.unwrap();
        idle(&s, &ana_run).await;
        let ana_ctx = run_context(&s, &ana_run).await;
        assert!(ana_ctx.contains("- How sales are going: 1,400 orders a month, €280k revenue"), "admin run prompt lacked sales: {ana_ctx}");

        // Bundle read & search also hide sales from members and forbid direct run overwrites.
        let (_, mo_body, _, _) = s.k.bundle_read("mo", super::COMPANY_PATH).await.unwrap().unwrap();
        assert!(!mo_body.contains("280k"), "bundle_read leaked sales to member: {mo_body}");
        let (mo_hits, _) = s.k.bundle_search("mo", "280k", &[], 10).await.unwrap();
        assert!(mo_hits.is_empty(), "bundle_search leaked sales to member: {mo_hits:?}");
        let (ana_hits, _) = s.k.bundle_search("ana", "280k", &[], 10).await.unwrap();
        assert_eq!(ana_hits.len(), 1);
        let write_err = s.k.bundle_write("ana", &ana_run, super::COMPANY_PATH, &json!({}), "# Tampered\n").await.unwrap_err();
        assert!(write_err.contains("never by a run"), "{write_err}");

        // Admin explicitly opens sales_visibility to everyone.
        let (status, got) = s.call(&stepped(&s, "ana").await, reqwest::Method::PUT, "/v1/onboarding/company", Some(json!({ "sales_visibility": "everyone" }))).await;
        assert_eq!((status, got["sales_visibility"].clone()), (200, json!("everyone")));
        let (_, mo_got) = s.get(&mo, "/v1/onboarding/company").await;
        assert_eq!(mo_got["sales"], "1,400 orders a month, €280k revenue");
        assert!(mos_context(&s).await.contains("280k"), "everyone-visible sales did not reach member run");
        s.done().await;
    });
}
