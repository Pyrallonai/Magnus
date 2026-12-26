//! The tools a chat turn may call besides reads, in the order
//! `tools::chat_specs` offers them: show an answer, start a task, propose a
//! schedule the person confirms in the thread, and control their tasks and
//! schedules, each kind offered as one tool of several actions; then
//! `find_tools` and `use_tool`.
use super::run_tools::component;
use super::{Class, Decl, Describe, Exec, Need, Offer, Taint};
use crate::tools::{obj, Audience, Label, Risk};
use crate::tools_core::Op;
use serde_json::{json, Value};

const CHAT: Offer = Offer::Chat;
const CHAT_READ: Class = Class::new("chat", Risk::Read, Label::PRINCIPAL, Audience::Private);
const CHAT_WRITE: Class = Class::new("chat", Risk::ReversibleWrite, Label::PRINCIPAL, Audience::Private);

fn id() -> Value {
    obj(json!({ "id": { "type": "string" } }), &["id"])
}

fn suggest(d: &Describe) -> Value {
    let evidence = json!({ "type": "array", "minItems": 1, "description": d("suggest.evidence"), "items": { "type": "object", "properties": {
        "call": { "type": "string" }, "task": { "type": "string" }, "shows": { "type": "string" }
    }, "required": ["shows"] } });
    obj(
        json!({
            "title": { "type": "string" },
            "goal": { "type": "string" },
            "evidence": evidence,
            "permissions": { "type": "array", "minItems": 1, "items": { "type": "string" } },
            "every_minutes": { "type": "integer" }, "daily_at": { "type": "string" }, "until": { "type": "string" }, "max_runs": { "type": "integer" }
        }),
        &["title", "goal", "evidence", "permissions"],
    )
}

pub(super) static DECLS: &[Decl] = &[
    Decl::record("show", CHAT, |_| obj(json!({ "components": { "type": "array", "minItems": 1, "items": component(crate::compose::SHOWN) } }), &["components"])),
    // Start a task, or set up a schedule, at the person's request (spec rev
    // 140: asking grants the work). Both carry the turn's taint. No budget is
    // the model's to set: a task's comes from the server (spec rev 133).
    Decl::names("tasks", Offer::Merged, super::actions::schema).doing("Managing tasks"),
    Decl::names("schedules", Offer::Merged, super::actions::schema).doing("Managing schedules"),
    Decl::names("artifact", Offer::Merged, super::actions::schema).doing("Working on a document"),
    Decl::tool("create_task", CHAT_WRITE, Exec::Core(Op::CreateTask), CHAT, |_| {
        obj(json!({ "goal": { "type": "string" }, "title": { "type": "string" }, "grant": { "type": "string" } }), &["goal", "title"])
    }),
    Decl::tool("create_schedule", CHAT_READ, Exec::Core(Op::CreateSchedule), CHAT, |_| {
        obj(
            json!({ "title": { "type": "string" }, "goal": { "type": "string" }, "every_minutes": { "type": "integer" }, "daily_at": { "type": "string" }, "until": { "type": "string" }, "max_runs": { "type": "integer" } }),
            &["title", "goal"],
        )
    }),
    // People on this server by name, and sharing this chat with them: at the
    // turn's end when the person named them, else a card that opens its share
    // review (decisions/2026-12-10-asked-in-chat-is-done.md).
    Decl::tool("find_people", CHAT_READ, Exec::Core(Op::FindPeople), CHAT, |_| obj(json!({ "name": { "type": "string" } }), &[])),
    Decl::tool("share_chat", CHAT_READ, Exec::Core(Op::ShareChat), CHAT, |_| {
        obj(json!({ "people": { "type": "array", "minItems": 1, "items": { "type": "string" } } }), &["people"])
    }),
    // Magnus's own idea, from chat, a task or a review: a card the person
    // accepts with one action (a task or a schedule starts), puts off or
    // declines. Nothing happens until they accept.
    Decl::tool("suggest", CHAT_READ, Exec::Core(Op::Suggest), CHAT, suggest),
    // A grant card, when the person asked for standing authority over a
    // kind of their work (#235): nothing is granted until they accept it.
    // Revoking one of theirs at their word only narrows what Magnus may do.
    Decl::tool("revoke_grant", CHAT_WRITE, Exec::Core(Op::RevokeGrant), CHAT, |_| obj(json!({ "grant": { "type": "string" } }), &["grant"])),
    Decl::tool("bundle_share", Class::new("bundle", Risk::ReversibleWrite, Label::PRINCIPAL, Audience::Private), Exec::Core(Op::Bundle), CHAT, |_| {
        obj(json!({ "path": { "type": "string" }, "groups": { "type": "array", "items": { "type": "string" } }, "everyone": { "type": "boolean" } }), &["path"])
    }),
    // Control of the person's own tasks and schedules, as the app's buttons
    // (behavior spec, Tasks and schedules in conversation). What they list
    // carries what their runs read.
    Decl::tool("list_tasks", CHAT_READ, Exec::Core(Op::Control), CHAT, |_| obj(json!({ "limit": { "type": "integer" } }), &[])).taint(Taint::Listed),
    Decl::tool("list_schedules", CHAT_READ, Exec::Core(Op::Control), CHAT, |_| obj(json!({}), &[])).taint(Taint::Listed),
    Decl::tool("get_task", CHAT_READ, Exec::Core(Op::Control), CHAT, |_| id()).taint(Taint::Listed),
    Decl::tool("get_schedule", CHAT_READ, Exec::Core(Op::Control), CHAT, |_| id()).taint(Taint::Listed),
    Decl::tool("cancel_task", CHAT_WRITE, Exec::Core(Op::Control), CHAT, |_| id()),
    Decl::tool("pause_schedule", CHAT_WRITE, Exec::Core(Op::Control), CHAT, |_| id()),
    Decl::tool("resume_schedule", CHAT_WRITE, Exec::Core(Op::Control), CHAT, |_| id()),
    Decl::tool("edit_schedule", CHAT_WRITE, Exec::Core(Op::Control), CHAT, |_| {
        obj(
            json!({ "id": { "type": "string" }, "every_minutes": { "type": "integer" }, "daily_at": { "type": "string" }, "until": { "type": "string" }, "max_runs": { "type": "integer" } }),
            &["id"],
        )
    }),
    Decl::tool("cancel_schedule", CHAT_WRITE, Exec::Core(Op::Control), CHAT, |_| id()),
    // Past `LOAD_ALL` tools across the person's connected apps, a run is
    // offered only those it found with this (connectors spec: tools searched
    // across connectors and full schemas loaded on demand).
    Decl::tool(
        "find_tools",
        Class::new("apps", Risk::Read, Label::PRINCIPAL, Audience::Private),
        Exec::Core(Op::FindTools),
        Offer::FindTools,
        |_| json!({ "type": "object", "properties": { "query": { "type": "string" }, "cursor": { "type": "integer" }, "known_revs": { "type": "object" } }, "required": ["query"] }),
    ),
    // Reopen any byte range of an earlier compacted tool result in this run without re-running the tool.
    Decl::tool(
        "read_result",
        Class::new("evidence", Risk::Read, Label::PRINCIPAL, Audience::Private),
        Exec::Core(Op::ReadResult),
        Offer::Run(Need::Always),
        |_| json!({ "type": "object", "properties": { "call_id": { "type": "string" }, "offset": { "type": "integer" }, "limit": { "type": "integer" } }, "required": ["call_id"] }),
    ),
    // A found tool is called through this, so the tool list a run started
    // with stays the same and the provider's cache of it holds.
    Decl::names(
        super::USE_TOOL,
        Offer::FindTools,
        |_| json!({ "type": "object", "properties": { "name": { "type": "string" }, "input": { "type": "object" } }, "required": ["name", "input"] }),
    ),
];
