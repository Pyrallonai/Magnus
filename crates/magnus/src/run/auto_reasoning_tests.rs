//! Auto reasoning against a booted kernel and a model adapter served here:
//! a run left on Auto has its level chosen once, at low effort, and every
//! step carries it; a person's pick makes no call; a choice that fails or
//! names no level leaves the provider's default; a recorded choice is
//! reused; Magnus's own runs and sub-agents make no call.

use super::*;
use crate::admin_app::tests::{server_with, Server};
use axum::Router;
use magnus_adapter_proto::{self as proto, ErrorClass, Event, Request, Usage};
use std::sync::{Arc, Mutex};

/// Longer than a run on the served model takes to stop.
const DRIVE_WAIT_SECS: Duration = Duration::from_secs(60);
/// The loop's futures are deep: the server runs its workers on stacks of
/// this size, and so does the test that drives a run.
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

/// How the served model answers the choice call.
#[derive(Clone)]
enum Choice {
    /// It calls the tool with this input.
    Calls(Value),
    /// It writes this text instead.
    Writes(&'static str),
    /// The provider fails.
    Fails,
}

/// What a call to the served model was: the choice, an agent step, or
/// another of the kernel's calls.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    Choice,
    Step,
    Other,
}

/// Each call the served model was asked, with the effort it carried.
type Log = Arc<Mutex<Vec<(Asked, Option<String>)>>>;

/// A model adapter served in this process, which records the effort each
/// call carried.
#[derive(Clone)]
struct Fake {
    choice: Choice,
    asked: Log,
}

impl Fake {
    fn asked(&self, kind: Asked) -> Vec<Option<String>> {
        self.asked.lock().unwrap().iter().filter(|(k, _)| *k == kind).map(|(_, e)| e.clone()).collect()
    }
}

async fn answer(f: Fake, req: Request, mut sink: proto::Sink) -> anyhow::Result<()> {
    match req {
        Request::Quote { .. } => sink.send(&Event::Quote { input_usd: 0.0, output_usd: 0.01 }).await,
        Request::EstimatePrompt(_) => sink.send(&Event::PromptSize { input_tokens: 10 }).await,
        Request::Complete(p) => {
            let named = |n: &str| p.tools.iter().any(|t| t.name == n);
            let kind = if named(CHOICE_TOOL) {
                Asked::Choice
            } else if named("task_complete") {
                Asked::Step
            } else {
                Asked::Other
            };
            f.asked.lock().unwrap().push((kind, p.settings["reasoning_effort"].as_str().map(String::from)));
            sink.send(&Event::Usage(Usage { input_tokens: 10, output_tokens: 5, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.002 })).await?;
            match (kind, &f.choice) {
                (Asked::Choice, Choice::Calls(input)) => sink.send(&Event::ToolCall { id: "c1".into(), name: CHOICE_TOOL.into(), input: input.clone() }).await?,
                (Asked::Choice, Choice::Writes(text)) => sink.send(&Event::Text { text: (*text).into() }).await?,
                (Asked::Choice, Choice::Fails) => return sink.error(ErrorClass::Unavailable, "the provider fell over").await,
                _ => sink.send(&Event::Text { text: "Working on it.".into() }).await?,
            }
            sink.send(&Event::ServedModel { id: p.model }).await?;
            sink.send(&Event::Done { stop: "end".into() }).await
        }
        _ => sink.error(ErrorClass::InvalidRequest, "not served here").await,
    }
}

/// A server whose model `fake/m` answers the choice as `choice`.
async fn boot(choice: Choice) -> (Server, Fake) {
    let s = server_with("", |_| Router::new()).await;
    // The request's words are read from the content store.
    s.store().await.batch_execute(&crate::log::content_walls_sql("postgres")).await.unwrap();
    let f = Fake { choice, asked: Arc::default() };
    let socket = std::env::temp_dir().join(format!("ar-{}.sock", crate::kernel::new_id("fake")));
    let served = f.clone();
    let path = socket.clone();
    tokio::spawn(async move { proto::serve(&path, move |req, sink| answer(served.clone(), req, sink)).await });
    while !socket.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    s.k.adapters.install_served("fake", socket).await;
    (s, f)
}

async fn emit(s: &Server, actor: &str, e: Value) {
    s.k.emit(actor, serde_json::from_value(e).unwrap()).await.unwrap();
}

/// mo's run `id` on the fake model, picked at `reasoning` (None: Auto),
/// from `chat` when given. Not driven.
async fn run(s: &Server, id: &str, reasoning: Option<&str>, chat: Option<Value>) -> Run {
    let mut config = json!({ "adapter": "fake", "model": "m", "max_retries": 0, "max_tokens": 100, "budget": { "max_model_calls": 3, "max_actions": 9, "max_usd": 50.0 }, "verifier": false, "instructions": "", "harness": "" });
    if let Some(r) = reasoning {
        config["reasoning"] = json!(r);
    }
    let mut e =
        json!({ "kind": "task_created", "task": format!("t-{id}"), "run": id, "person": "mo", "text": "Plan a two-week trip to Japan and book the hotels.", "config": config });
    if let Some(c) = chat {
        e["chat"] = c;
    }
    emit(s, "person:mo", e).await;
    current(s, id)
}

fn current(s: &Server, id: &str) -> Run {
    s.k.read(|st| st.runs[id].clone())
}

/// Every `reasoning_chosen` recorded for `id`.
async fn chosen(s: &Server, id: &str) -> Vec<ReasoningChosenPayload> {
    s.k.run_events(id)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.ev {
            Ev::ReasoningChosen(p) => Some(p),
            _ => None,
        })
        .collect()
}

/// A run left on Auto has its level chosen once, at low effort and charged
/// to it, before its first step; every step then carries that level.
#[test]
fn auto_chooses_a_level_once_and_every_step_carries_it() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(WORKER_STACK_BYTES).build().unwrap();
    rt.block_on(async {
        tokio::spawn(async {
            let (s, f) = boot(Choice::Calls(json!({ "level": "high" }))).await;
            run(&s, "r1", None, None).await;
            let said = format!("{:?}", tokio::time::timeout(DRIVE_WAIT_SECS, s.k.clone().drive("r1")).await);
            assert_eq!(f.asked(Asked::Choice), [Some("low".to_string())], "the choice was not made once at low: {said}");
            let steps = f.asked(Asked::Step);
            assert!(!steps.is_empty(), "the run took no step: {said}");
            assert!(steps.iter().all(|e| e.as_deref() == Some("high")), "a step did not carry the chosen level: {steps:?}");
            let r = current(&s, "r1");
            assert_eq!(r.reasoning(), Some("high"));
            assert_eq!(r.config.reasoning, None, "the pinned configuration changed");
            assert!(r.aux_calls >= 1 && r.usd > 0.0, "the choice was not charged to the run");
            assert_eq!(chosen(&s, "r1").await.len(), 1, "the choice was not recorded once");
            s.done().await;
        })
        .await
        .unwrap()
    })
}

/// A level the person picked is used as it is: no choice call, nothing recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_picked_level_makes_no_choice_call() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "high" }))).await;
    let r = run(&s, "r1", Some("medium"), None).await;
    assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some("medium"));
    assert!(f.asked(Asked::Choice).is_empty(), "a picked level was second-guessed");
    assert!(chosen(&s, "r1").await.is_empty());
    s.done().await;
}

/// A choice that fails, or names no level of the three, leaves the
/// provider's default; it is recorded, so the run does not ask again.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_or_invalid_choice_leaves_the_default() {
    for (i, choice) in [Choice::Fails, Choice::Calls(json!({ "level": "extreme" })), Choice::Writes("medium, I think")].into_iter().enumerate() {
        let (s, f) = boot(choice).await;
        let id = format!("r{i}");
        let r = run(&s, &id, None, None).await;
        assert_eq!(s.k.reasoning_for(&r).await.unwrap(), None, "case {i} gave a level");
        let r = current(&s, &id);
        assert_eq!(r.auto_reasoning, Some(None), "case {i} was not recorded");
        assert_eq!(s.k.reasoning_for(&r).await.unwrap(), None);
        assert_eq!(f.asked(Asked::Choice).len(), 1, "case {i} asked again");
        let recorded = chosen(&s, &id).await;
        assert!(recorded.len() == 1 && recorded[0].why.is_some(), "case {i}: {recorded:?}");
        s.done().await;
    }
}

/// The choice written as the reply's text, bare or fenced, counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_choice_written_as_text_counts() {
    let (s, _) = boot(Choice::Writes("```json\n{\"level\": \"Medium\"}\n```")).await;
    let r = run(&s, "r1", None, None).await;
    assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some("medium"));
    s.done().await;
}

/// A run resumed after a restart reads its recorded level: no call.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_reuses_the_recorded_level() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "low" }))).await;
    run(&s, "r1", None, None).await;
    emit(&s, "kernel", json!({ "kind": "reasoning_chosen", "run": "r1", "level": "high" })).await;
    let r = current(&s, "r1");
    assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some("high"));
    assert!(f.asked(Asked::Choice).is_empty(), "a recorded choice was made again");
    // The run's log folds to the same level from the start, as at a boot.
    let mut st = crate::state::State::default();
    for e in s.k.run_events("r1").await.unwrap() {
        st.apply(&e);
    }
    assert_eq!(st.runs["r1"].reasoning(), Some("high"));
    s.done().await;
}

/// Magnus's own opener and a sub-agent make no choice call: the opener's
/// text is the server's, and a sub-agent carries its parent's level.
#[tokio::test(flavor = "multi_thread")]
async fn magnus_own_runs_and_sub_agents_make_no_call() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "high" }))).await;
    let opener = run(&s, "r1", None, Some(json!({ "thread": "th1", "turn": true, "opener": {} }))).await;
    assert_eq!(s.k.reasoning_for(&opener).await.unwrap(), None);
    run(&s, "r2", None, None).await;
    let child = run(&s, "r3", None, None).await;
    s.k.emit("kernel", Ev::SubAgent(crate::sub_agents::SubAgent { child: "r3".into(), parent: "r2".into(), tools: vec![] })).await.unwrap();
    assert_eq!(s.k.reasoning_for(&child).await.unwrap(), None);
    assert!(f.asked(Asked::Choice).is_empty(), "a choice was made for Magnus's own run or a sub-agent");
    s.done().await;
}

/// What the choice is shown: the request with who said it, and a chat
/// turn's latest earlier lines, each cut short.
#[tokio::test(flavor = "multi_thread")]
async fn the_choice_is_shown_the_request_and_the_lines_before_it() {
    let (s, _) = boot(Choice::Calls(json!({ "level": "low" }))).await;
    let long = "x".repeat(PART_MAX_CHARS * 2);
    let conversation: Vec<Value> = (0..6).map(|i| json!({ "role": if i % 2 == 0 { "person" } else { "you" }, "text": format!("line {i} {long}") })).collect();
    let r = run(&s, "r1", None, Some(json!({ "thread": "th1", "turn": true, "conversation": conversation }))).await;
    let doc: Value = serde_json::from_str(&request_doc(&s.k.run_words(&r).await.unwrap())).unwrap();
    let earlier = doc["earlier"].as_array().unwrap();
    assert_eq!(earlier.len(), EARLIER_MAX_PARTS);
    assert!(earlier[0]["text"].as_str().unwrap().starts_with("line 2"), "{earlier:?}");
    assert!(earlier.iter().all(|p| p["text"].as_str().unwrap().chars().count() <= PART_MAX_CHARS));
    assert_eq!(doc["request"], json!([{ "from": "person", "text": "Plan a two-week trip to Japan and book the hotels." }]));
    s.done().await;
}

#[test]
fn a_level_is_read_from_the_tool_or_its_text() {
    let call = |input: Value| vec![Block::ToolCall { id: "c".into(), name: CHOICE_TOOL.into(), input }];
    assert_eq!(level_of(&call(json!({ "level": "high" }))).as_deref(), Some("high"));
    assert_eq!(level_of(&call(json!({ "level": " Low " }))).as_deref(), Some("low"));
    assert_eq!(level_of(&call(json!({ "level": "off" }))), None, "off is the person's to pick");
    assert_eq!(level_of(&call(json!({}))), None);
    assert_eq!(level_of(&[Block::Text { text: "{\"level\":\"medium\"}".into() }]).as_deref(), Some("medium"));
    assert_eq!(level_of(&[Block::Text { text: "high".into() }]), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn r13_short_messages_are_not_short_circuited_by_coded_phrase_lists_and_cuts_do_not_escalate() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "high" }))).await;
    s.store().await.batch_execute(&crate::log::content_walls_sql("postgres")).await.unwrap();
    let config = json!({ "adapter": "fake", "model": "m", "max_retries": 0, "max_tokens": 100, "budget": { "max_model_calls": 3, "max_actions": 9, "max_usd": 50.0 }, "verifier": false, "instructions": "", "harness": "" });
    emit(&s, "person:mo", json!({ "kind": "task_created", "task": "t-hi", "run": "r-hi", "person": "mo", "text": "Thanks!", "config": config })).await;
    let r = current(&s, "r-hi");
    // No coded phrase heuristic overrides model selection.
    assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some("high"));
    assert_eq!(f.asked(Asked::Choice).len(), 1);

    // Persisted auto_reasoning choice stays stable even if historical context_reset events exist.
    for (id, start) in [("r-low", "low"), ("r-med", "medium"), ("r-high", "high")] {
        run(&s, id, None, None).await;
        emit(&s, "kernel", json!({ "kind": "reasoning_chosen", "run": id, "level": start })).await;
        emit(&s, "kernel", json!({ "kind": "context_reset", "run": id, "from": 0, "to": 1, "signal": "loop", "note": "reset" })).await;
        let r = current(&s, id);
        assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some(start), "historical cut must not escalate {start}");
    }
    s.done().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn work_turn_triggers_auto_reasoning_with_server_wake_context() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "high" }))).await;
    let config = json!({ "adapter": "fake", "model": "m", "max_retries": 0, "max_tokens": 100, "budget": { "max_model_calls": 3, "max_actions": 9, "max_usd": 50.0 }, "verifier": false, "instructions": "", "harness": "" });
    s.k.emit(
        "kernel",
        Ev::OpenWork(crate::open_work::Change::CommandApplied(Box::new(crate::open_work::CommandApplied {
            v: 1,
            id: "ow_wt".into(),
            person: "mo".into(),
            run: None,
            command_id: "cmd_wt".into(),
            command_digest: "d_wt".into(),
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
            what: "Track vendor quote".into(),
            waiting_from: String::new(),
            note: String::new(),
            reason: String::new(),
            blocker_summary: String::new(),
        }))),
    )
    .await
    .unwrap();
    emit(
        &s,
        "kernel",
        json!({ "kind": "task_created", "task": "t_wt", "run": "r_wt", "person": "mo", "text": "Work item wake: vendor replied with revised quote.", "chat": { "thread": "th_wt", "turn": true }, "config": config }),
    )
    .await;
    s.k.emit("kernel", Ev::OpenWork(crate::open_work::Change::TurnStarted { id: "ow_wt".into(), person: "mo".into(), run: "r_wt".into(), why: crate::open_work::Why::Replied }))
        .await
        .unwrap();
    let r = current(&s, "r_wt");
    assert_eq!(s.k.run_kind(&r.id), crate::run::kind::RunKind::WorkTurn);
    assert_eq!(s.k.reasoning_for(&r).await.unwrap().as_deref(), Some("high"), "WorkTurn must choose reasoning via model");
    assert_eq!(f.asked(Asked::Choice).len(), 1);
    s.done().await;
}

/// Phase 5B: On Auto runs, deterministic step complexity re-tiering de-escalates
/// after a clean catalog discovery hop (`find_tools`) and escalates on tool
/// errors or artifact verification failures — with zero extra choice calls.
#[tokio::test(flavor = "multi_thread")]
async fn per_step_complexity_retiering_adjusts_auto_runs_without_extra_calls() {
    let (s, f) = boot(Choice::Calls(json!({ "level": "medium" }))).await;
    let r0 = run(&s, "r_step", None, None).await;
    assert_eq!(s.k.reasoning_for(&r0).await.unwrap().as_deref(), Some("medium"));
    assert_eq!(f.asked(Asked::Choice).len(), 1);

    // Step 0 called `find_tools` and succeeded -> Step 1 de-escalates to `low`.
    s.k.emit(
        "kernel",
        Ev::ModelReply(crate::events::ModelReplyPayload {
            run: "r_step".into(),
            step: 0,
            blocks: vec![Block::ToolCall { id: "c_disc".into(), name: "find_tools".into(), input: json!({ "query": "mail" }) }],
            state: None,
            usage: Usage { input_tokens: 10, output_tokens: 5, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.001 },
            served_model: "fake/m".into(),
            stop: "tool_use".into(),
        }),
    )
    .await
    .unwrap();
    s.k.emit(
        "kernel",
        Ev::ToolResult {
            run: "r_step".into(),
            call_id: "c_disc".into(),
            key: None,
            status: "ok".into(),
            text: "found mail__send".into(),
            is_error: false,
            label: crate::tools::Label::default(),
            data: None,
            sources: vec![],
            check: false,
        },
    )
    .await
    .unwrap();
    let r_after_disc = current(&s, "r_step");
    assert_eq!(s.k.reasoning_for(&r_after_disc).await.unwrap().as_deref(), Some("low"), "pure discovery hop must de-escalate medium -> low");

    // Step 1 called `artifact_create` and got a verification mismatch -> Step 2 escalates to `high`.
    s.k.emit(
        "kernel",
        Ev::ModelReply(crate::events::ModelReplyPayload {
            run: "r_step".into(),
            step: 1,
            blocks: vec![Block::ToolCall { id: "c_art".into(), name: "artifact".into(), input: json!({ "action": "create" }) }],
            state: None,
            usage: Usage { input_tokens: 10, output_tokens: 5, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.001 },
            served_model: "fake/m".into(),
            stop: "tool_use".into(),
        }),
    )
    .await
    .unwrap();
    s.k.emit(
        "kernel",
        Ev::ToolResult {
            run: "r_step".into(),
            call_id: "c_art".into(),
            key: None,
            status: "ok".into(),
            text: "formula error".into(),
            is_error: false,
            label: crate::tools::Label::default(),
            data: Some(json!({ "verification": { "ok": false, "formula_errors": 2 } })),
            sources: vec![],
            check: false,
        },
    )
    .await
    .unwrap();
    let r_after_err = current(&s, "r_step");
    assert_eq!(s.k.reasoning_for(&r_after_err).await.unwrap().as_deref(), Some("high"), "verification mismatch must escalate to high");
    assert_eq!(f.asked(Asked::Choice).len(), 1, "re-tiering must never issue extra LLM choice calls");
    s.done().await;
}
