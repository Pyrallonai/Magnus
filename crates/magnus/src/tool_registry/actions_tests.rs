use super::*;
use crate::tool_registry::{Call, Called};
use serde_json::json;

/// What a model's call of `name` with `input` is.
fn called(name: &str, input: &Value) -> Called {
    let block = magnus_adapter_proto::Block::ToolCall { id: "c1".into(), name: name.into(), input: input.clone() };
    Call::of(&block).map(|c| c.called).unwrap_or_else(|| panic!("{name} is no call"))
}

fn tool(name: &str, input: Value) -> Called {
    Called::Tool { name: name.into(), input }
}

fn tool_name(c: &Called) -> &str {
    match c {
        Called::Tool { name, .. } => name,
        Called::Unresolved { named, .. } => panic!("{named} was not read as a tool"),
    }
}

fn every_spec() -> Vec<ToolSpec> {
    let mut v = crate::tools::builtin_specs(true, true, true, true);
    v.extend(crate::tools::chat_specs());
    v.extend(crate::their_computer::specs(&[]));
    v.extend(crate::tools_ui::specs());
    v
}

fn actions_of(t: &ToolSpec) -> Vec<String> {
    t.input_schema["properties"][ACTION]["enum"].as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Production, 14 days to 2026-12-03: of 89 built-ins, 35 were never
/// called; the schedules took 7 tools, a browser 15 and the computer's
/// screen 5. Each kind of work is one tool now, offered in place of its
/// actions' tools.
#[test]
fn each_kind_of_work_is_one_tool_in_place_of_its_actions() {
    let all = every_spec();
    let merged = merge(all.clone());
    let names: Vec<&str> = merged.iter().map(|t| t.name.as_str()).collect();
    for m in MERGED {
        assert_eq!(names.iter().filter(|n| **n == m.name).count(), 1, "{} is not offered once: {names:?}", m.name);
        for (_, tool, _) in m.members() {
            assert!(!names.contains(&tool), "{tool} is still offered beside {}", m.name);
        }
    }
    let removed = all.len() - merged.len();
    assert!(removed >= 25, "only {removed} fewer tools");
    let browser = merged.iter().find(|t| t.name == "browser").map(actions_of).unwrap_or_default();
    assert_eq!(browser, ["navigate", "snapshot", "click", "type", "select", "scroll", "key", "back", "screenshot", "network_log", "downloads", "upload", "sign_in"]);
    let before = |v: &[ToolSpec], name: &str| v.iter().position(|t| t.name == name).and_then(|i| i.checked_sub(1)).map(|i| v[i].name.clone());
    assert_eq!(before(&merged, "tasks"), before(&all, "create_task"), "tasks is not where create_task was");
}

/// A run is offered only the actions whose tools it was offered: a
/// server with no computer offers no signed-in identity.
#[test]
fn a_tool_offers_only_the_actions_it_was_given() {
    let browser_only = merge(crate::tools::builtin_specs(false, false, true, false));
    let b = browser_only.iter().find(|t| t.name == "browser").cloned();
    let Some(b) = b else { panic!("no browser: {:?}", browser_only.iter().map(|t| &t.name).collect::<Vec<_>>()) };
    assert_eq!(actions_of(&b), ["navigate", "snapshot", "click", "type", "select", "scroll", "key", "back", "screenshot", "network_log", "downloads", "upload"]);
    assert!(b.input_schema["properties"].get(IDENTITY).is_none(), "an identity is offered with no computer");
    assert!(!b.description.contains(", with identity"), "{}", b.description);
    let some: Vec<ToolSpec> = crate::tools::chat_specs().into_iter().filter(|t| t.name == "list_schedules" || t.name == "create_schedule").collect();
    let only = merge(some);
    assert_eq!(only.len(), 1);
    assert_eq!(actions_of(&only[0]), ["create", "list"]);
    assert!(only[0].description.contains("- create (title, goal): "), "{}", only[0].description);
    assert!(!only[0].description.contains("- pause"), "{}", only[0].description);
    assert!(merge(vec![]).is_empty());
}

/// Everything that reads what was called reads the action's own tool and
/// input, so the boundary judges a call by the action it names.
#[test]
fn a_call_is_the_call_of_its_actions_tool() {
    assert_eq!(called("schedules", &json!({ "action": "pause", "id": "s1" })), tool("pause_schedule", json!({ "id": "s1" })));
    assert_eq!(called("browser", &json!({ "action": "click", "target": "e3" })), tool("browser_click", json!({ "target": "e3" })));
    assert_eq!(
        called("browser", &json!({ "action": "click", "target": "e3", "identity": "id_1" })),
        tool("browser_as_click", json!({ "target": "e3", "identity": "id_1" })),
        "a signed-in identity's browser is not its own tool"
    );
    assert_eq!(tool_name(&called("browser", &json!({ "action": "click", "target": "e3", "identity": "" }))), "browser_click");
    let found = json!({ "name": "browser", "input": { "action": "navigate", "url": "https://example.com" } });
    assert_eq!(called("use_tool", &found), tool("browser_navigate", json!({ "url": "https://example.com" })), "a found tool's action is not read");
    assert_eq!(tool_name(&called("computer", &json!({ "action": "key", "keys": "ctrl+s", "identity": "id_1" }))), "computer_key", "an identity changed a tool that has none");
    assert_eq!(called("memory_search", &json!({ "action": "list" })), tool("memory_search", json!({ "action": "list" })), "a tool of one action was read as several");
}

/// The person's computer is one tool, its actions its own tools.
#[test]
fn the_persons_computer_is_one_tool() {
    let merged = merge(crate::their_computer::specs(&[]));
    assert_eq!(merged.len(), 1, "{:?}", merged.iter().map(|t| &t.name).collect::<Vec<_>>());
    assert_eq!(actions_of(&merged[0]), ["read", "write", "edit", "delete", "run", "capture", "click", "type", "key", "scroll"]);
    assert_eq!(called("their_computer", &json!({ "action": "click", "x": 3, "y": 4 })), tool("local_click", json!({ "x": 3, "y": 4 })));
    assert_eq!(tool_name(&called("their_computer", &json!({ "action": "run", "command": "ls" }))), "local_exec");
}

/// A call that names no action of the tool, or one it does not take, is
/// no tool's call: it is told what the tool takes, and has no class.
#[test]
fn a_call_with_no_action_is_told_the_actions() {
    for bad in [json!({}), json!({ "action": "fly" }), json!({ "action": "sign_in", "password_field": "e2" })] {
        let Called::Unresolved { named, takes } = called("browser", &bad) else { panic!("{bad} was read as a tool") };
        assert_eq!(named, "browser");
        assert!(takes.contains("navigate, snapshot") && takes.contains("sign_in") && takes.contains(IDENTITY), "{takes}");
    }
    let Called::Unresolved { takes, .. } = called("tasks", &json!({ "action": "fly" })) else { panic!("tasks fly was read as a tool") };
    assert!(takes.contains("create, list, get, cancel"), "{takes}");
    for m in MERGED {
        assert!(crate::tools::builtin(m.name).is_none(), "{} has a class", m.name);
        assert_eq!(crate::tools_core::op(m.name), None, "{} is carried out itself", m.name);
        for (_, tool, _) in m.members() {
            // A core action is a declared tool; the person's computer's are
            // its family's; an artifact's are run records.
            let core = super::super::decl(tool).is_some_and(|d| d.offer != super::super::Offer::Merged);
            let record = crate::tools::RECORDS.contains(&tool);
            assert!(core || record || crate::families::Family::of(tool) == Some(crate::families::Family::Local), "{tool} is not an action's tool");
            assert_eq!(merged_of(tool).map(|m| m.name), Some(m.name));
        }
    }
}
