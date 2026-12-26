//! What a model call costs: a run's context against a kernel booted on a
//! fresh database. Its system context is the same from one run to the next
//! (the time is in its first message), a long run's older results are
//! compacted while its newest stay whole, and the browser's and computer's
//! tools are offered once found.

use super::compaction::{COMPACTED_RESULT_BYTES, KEEP_WHOLE_RESULT_STEPS};
use super::finding::group;
use crate::admin_app::tests::{server_with, Server};
use axum::Router;
use magnus_adapter_proto::{Block, Message};
use serde_json::{json, Value};

/// The kernel's futures are deep: the server runs them on worker threads
/// of this size (`cli.rs`), and so do these tests.
const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
/// How long each made-up result is, in bytes.
const RESULT_BYTES: usize = 10_000;
/// How many replies the long run has.
const LONG_RUN_REPLIES: usize = 20;

fn on_big_stacks(f: impl std::future::Future<Output = ()> + Send + 'static) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(WORKER_STACK_BYTES).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() })
}

async fn emit(s: &Server, actor: &str, e: Value) {
    s.k.emit(actor, serde_json::from_value(e).unwrap()).await.unwrap();
}

/// A server whose log keeps people's words apart, as production's does:
/// a run's context recalls its task's words from there.
async fn booted() -> Server {
    let s = server_with("", |_| Router::new()).await;
    s.store().await.batch_execute(&crate::log::content_walls_sql("postgres")).await.unwrap();
    s
}

/// mo's run `run`, created but not driven.
async fn run_of_mos(s: &Server, run: &str) {
    let config = json!({ "adapter": "a", "model": "m", "max_retries": 0, "max_tokens": 1, "budget": { "max_model_calls": 99, "max_actions": 99, "max_usd": 4.0 }, "verifier": false, "instructions": "", "harness": "" });
    emit(s, "person:mo", json!({ "kind": "task_created", "task": format!("t_{run}"), "run": run, "person": "mo", "text": "Unsubscribe me from the shop mail.", "config": config }))
        .await;
}

/// The run's reply `step` calls one read, whose result is `text`.
async fn reads(s: &Server, run: &str, step: usize, text: &str) {
    let call = format!("c{step}");
    let usage = json!({ "input_tokens": 1, "output_tokens": 1, "cost_usd": 0.0 });
    let blocks = json!([{ "type": "tool_call", "id": call, "name": "memory_search", "input": { "query": format!("q{step}") } }]);
    emit(s, "model", json!({ "kind": "model_reply", "run": run, "step": step, "blocks": blocks, "usage": usage, "served_model": "m", "stop": "tool_use" })).await;
    let intent = json!({ "kind": "intent", "run": run, "call_id": call, "step_id": call, "key": call, "tool": "memory_search", "input": {}, "issuer": "model" });
    let res = json!({ "kind": "tool_result", "run": run, "call_id": call, "key": call, "status": "done", "text": text, "is_error": false, "label": { "untrusted": false, "private": true } });
    for e in [intent, res] {
        emit(s, "kernel", e).await;
    }
}

async fn context(s: &Server, run: &str) -> (String, Vec<Message>) {
    let r = s.k.read(|st| st.runs[run].clone());
    s.k.context(&r).await.unwrap()
}

fn texts(m: &Message) -> String {
    m.content.iter().filter_map(|b| if let Block::Text { text } = b { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n")
}

fn result_of(msgs: &[Message], call: &str) -> String {
    msgs.iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            Block::ToolResult { call_id, content, .. } if call_id == call => {
                Some(content.iter().filter_map(|c| if let Block::Text { text } = c { Some(text.clone()) } else { None }).collect::<String>())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call}"))
}

/// The system context carried the run's start time, so no two runs' were
/// alike and no turn read the last one's from the provider's cache.
#[test]
fn the_system_context_carries_no_time_and_the_first_message_does() {
    on_big_stacks(async {
        let s = booted().await;
        run_of_mos(&s, "r_a").await;
        run_of_mos(&s, "r_b").await;
        let (sys_a, msgs) = context(&s, "r_a").await;
        let (sys_b, _) = context(&s, "r_b").await;
        assert!(!sys_a.contains("Current local time"), "the system context carries the run's time");
        assert_eq!(sys_a, sys_b, "two runs of one person have different system contexts");
        assert!(texts(&msgs[0]).contains("Current local time for "), "the run is not told its time");
    })
}

/// Every result of a long run was resent whole at every later call: an
/// hour of reading mail to unsubscribe cost 5% of a week's plan.
#[test]
fn a_long_runs_older_results_are_compacted_and_its_newest_kept_whole() {
    on_big_stacks(async {
        let s = booted().await;
        run_of_mos(&s, "r_long").await;
        for step in 1..=LONG_RUN_REPLIES {
            reads(&s, "r_long", step, &format!("mail {step}: {}", "x".repeat(RESULT_BYTES))).await;
        }
        let (_, msgs) = context(&s, "r_long").await;
        let first = result_of(&msgs, "c1");
        assert!(first.starts_with("mail 1: xxx"), "{}", &first[..40]);
        assert!(first.len() < COMPACTED_RESULT_BYTES + 200 && first.contains("left your context"), "an early result is whole: {} bytes", first.len());
        for step in LONG_RUN_REPLIES + 1 - KEEP_WHOLE_RESULT_STEPS..=LONG_RUN_REPLIES {
            assert!(result_of(&msgs, &format!("c{step}")).len() > RESULT_BYTES, "a newest result was compacted: c{step}");
        }
        let total: usize = msgs.iter().flat_map(|m| m.content.iter()).map(|b| serde_json::to_string(b).map(|j| j.len()).unwrap_or(0)).sum();
        assert!(total < LONG_RUN_REPLIES * RESULT_BYTES * 2 / 3, "the context is {total} bytes");
    })
}

/// Every call carried the 27 tools that drive a browser or a computer,
/// though most work opens neither. They are found on demand now, and `every`
/// (what a sub-agent may be given, what the verifier may call) still holds
/// them all.
///
/// Production, 2026-12-02: each find changed the tool list mid-run, so the
/// provider read the whole prompt again uncached, 30% of all uncached input;
/// starting runs with what their person found most did not help. Now what a
/// run finds never changes its tool list: found tools are called through
/// `use_tool`.
#[test]
fn the_tool_list_stays_the_same_when_a_run_finds_tools() {
    on_big_stacks(async {
        let s = booted().await;
        run_of_mos(&s, "r_find").await;
        let r = s.k.read(|st| st.runs["r_find"].clone());
        let names = |v: Vec<magnus_adapter_proto::ToolSpec>| v.into_iter().map(|t| t.name).collect::<Vec<_>>();
        let all = crate::tools::builtin_specs(true, true, true, true);
        let browser: Vec<String> = all.iter().filter(|t| group(&t.name) == Some("browser")).map(|t| t.name.clone()).collect();
        let before = s.k.with_found(&r, all.clone(), vec![], false);
        let offered = names(before.clone());
        assert!(!offered.iter().any(|t| group(t).is_some()), "an on-demand tool is offered: {offered:?}");
        for t in ["find_tools", "use_tool", "deliver_file", "task_complete"] {
            assert!(offered.contains(&t.to_string()), "{t} is not offered");
        }
        assert_eq!(names(s.k.with_found(&r, all.clone(), vec![], true)).len(), all.len(), "every tool is not every tool");

        let intent =
            json!({ "kind": "intent", "run": "r_find", "call_id": "f1", "step_id": "f1", "key": "f1", "tool": "find_tools", "input": { "query": "browser" }, "issuer": "model" });
        let res = json!({ "kind": "tool_result", "run": "r_find", "call_id": "f1", "key": "f1", "status": "done", "text": "found", "is_error": false, "data": { "found": browser }, "label": { "untrusted": false, "private": false } });
        for e in [intent, res] {
            emit(&s, "kernel", e).await;
        }
        let r = s.k.read(|st| st.runs["r_find"].clone());
        let after = s.k.with_found(&r, all, vec![], false);
        assert_eq!(serde_json::to_string(&after).ok(), serde_json::to_string(&before).ok(), "finding tools changed the tool list");
    })
}

/// A found tool is called through `use_tool`: a reply's calls are read as
/// the tool each names, and its input (`tool_registry::Call`).
#[test]
fn a_use_tool_call_is_the_call_of_the_tool_it_names() {
    let input = json!({ "name": "google__gmail_search_threads", "input": { "query": "from:bank" } });
    let reply = crate::state::Reply { step: 0, seq: 0, blocks: vec![Block::ToolCall { id: "c1".into(), name: "use_tool".into(), input }], state: None, stop: "tool_use".into() };
    let calls: Vec<_> = reply.calls().into_iter().filter_map(crate::tool_registry::Call::into_tool).collect();
    assert_eq!(calls, vec![("c1".to_string(), "google__gmail_search_threads".to_string(), json!({ "query": "from:bank" }))]);
}

/// A run is offered each kind of work as one tool, with the actions the one
/// rule of what it may use admits: a task sets up and reads schedules but
/// controls none, and has no tasks tool, since starting and cancelling
/// tasks is chat's.
#[test]
fn a_task_is_offered_the_schedule_actions_it_may_take() {
    on_big_stacks(async {
        let s = booted().await;
        run_of_mos(&s, "r_kinds").await;
        let r = s.k.read(|st| st.runs["r_kinds"].clone());
        let offered = s.k.tools_for(&r).await;
        let names: Vec<&str> = offered.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.iter().any(|n| crate::tool_registry::actions::merged_of(n).is_some()), "an action's tool is offered: {names:?}");
        assert!(!names.contains(&"tasks"), "a task is offered tasks: {names:?}");
        let Some(schedules) = offered.iter().find(|t| t.name == "schedules") else { panic!("no schedules: {names:?}") };
        assert_eq!(schedules.input_schema["properties"]["action"]["enum"], json!(["create", "list"]));
    })
}

/// Old `find_tools` schema dumps compact like any other early tool result so
/// long runs do not leak unbounded schema bytes (tools stay re-searchable on
/// demand; Revision 2 §1).
#[test]
fn compaction_compacts_old_find_tools_results() {
    on_big_stacks(async {
        let s = booted().await;
        run_of_mos(&s, "r_find_keep").await;
        let find_body = format!("{{\"tools\":[{{\"name\":\"gmail__list\",\"schema\":\"{}\"}}]}}", "s".repeat(6_000));
        let usage = json!({ "input_tokens": 1, "output_tokens": 1, "cost_usd": 0.0 });
        let blocks = json!([{ "type": "tool_call", "id": "c0", "name": "find_tools", "input": { "query": "gmail" } }]);
        emit(&s, "model", json!({ "kind": "model_reply", "run": "r_find_keep", "step": 0, "blocks": blocks, "usage": usage, "served_model": "m", "stop": "tool_use" })).await;
        emit(&s, "kernel", json!({ "kind": "intent", "run": "r_find_keep", "call_id": "c0", "step_id": "c0", "key": "c0", "tool": "find_tools", "input": {}, "issuer": "model" }))
            .await;
        emit(
            &s,
            "kernel",
            json!({ "kind": "tool_result", "run": "r_find_keep", "call_id": "c0", "key": "c0", "status": "done", "text": find_body, "is_error": false, "label": { "untrusted": false, "private": false } }),
        )
        .await;
        for step in 1..=LONG_RUN_REPLIES {
            reads(&s, "r_find_keep", step, &format!("mail {step}: {}", "x".repeat(RESULT_BYTES))).await;
        }
        let (_, msgs) = context(&s, "r_find_keep").await;
        let found = result_of(&msgs, "c0");
        assert!(found.contains("left your context"), "old find_tools result escaped compaction: {found}");
        assert!(result_of(&msgs, "c1").contains("left your context"), "ordinary early read was not compacted");
    })
}
