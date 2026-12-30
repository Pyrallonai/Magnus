//! A run's built-in tools and records, in the order `tools::builtin_specs`
//! offers them.
use super::{Class, Decl, Describe, Exec, Need, Offer, Taint, WebRead};
use crate::tools::{obj, Audience, Label, Risk};
use crate::tools_core::Op;
use serde_json::{json, Value};

const ALWAYS: Offer = Offer::Run(Need::Always);
const SEARCH: Offer = Offer::Run(Need::Search);
const SANDBOX: Offer = Offer::Run(Need::Sandbox);
const BROWSER: Offer = Offer::Run(Need::Browser);
const COMPUTER: Offer = Offer::Run(Need::Computer);
const SCREEN: Offer = Offer::Run(Need::Screen);

/// An attachment's `name`: a reference tells apart two that share a name
/// (`attachment_ref`).
fn attachment_name() -> Value {
    json!({ "type": "string", "description": "the attachment's name, or its reference (name#1a2b3c4d) as listed when several share a name" })
}

/// The person's own: it reaches no one and carries nothing in.
const fn mine(app: &'static str, risk: Risk) -> Class {
    Class::new(app, risk, Label::PRINCIPAL, Audience::Private)
}
const IN_SANDBOX: Class = mine("sandbox", Risk::Sandbox);
/// On the person's computer, which reaches registries, app hosts and pages
/// opened: what comes back may be anyone's words. Its screen shows what is
/// theirs, the pages they are signed in to included.
const ON_COMPUTER: Class = Class::new("sandbox", Risk::Sandbox, Label { untrusted: true, private: true }, Audience::Private);
const WEB: Class = Class::new("web", Risk::Read, Label::UNTRUSTED, Audience::Public);
const BROWSE: Class = Class::new("browser", Risk::Read, Label::UNTRUSTED, Audience::Public);
const BROWSE_ACT: Class = Class::new("browser", Risk::ReversibleWrite, Label::UNTRUSTED, Audience::Public);
/// Through a person's own sign-in: what it reads is theirs, and written by others.
const SIGNED_IN: Label = Label { untrusted: true, private: true };
const AS_READ: Class = Class::new("browser", Risk::Read, SIGNED_IN, Audience::Private);
const AS_ACT: Class = Class::new("browser", Risk::ReversibleWrite, SIGNED_IN, Audience::Private);
/// A write to the web whose address the sender of the person's mail chose:
/// a person's rule on the list's site takes it in, as it does a web read.
const UNSUBSCRIBE: Class = Class::new("web", Risk::ReversibleWrite, SIGNED_IN, Audience::Public);
const MEMORY: Class = mine("memory", Risk::ReversibleWrite);
const APPS: Class = mine("apps", Risk::Read);

const COMPUTER_WORDS: &str = "Working on its computer";
const PAGE_WORDS: &str = "Reading a page";
const BROWSING: &str = "Browsing";

/// One source of a noticed proposal (`onboarding::sources`): a mail,
/// event or item read (`handle`, `quote`), or a field a profile or settings
/// read states (`profile`: the tool called, `field`, `quote`: its value).
fn noticed_source() -> Value {
    json!({
        "type": "object",
        "properties": { "handle": { "type": "string" }, "profile": { "type": "string" }, "field": { "type": "string" }, "quote": { "type": "string" } },
        "required": ["quote"]
    })
}

fn target() -> Value {
    json!({ "type": "string", "description": "an element ref like e12 from the latest snapshot, or visible text" })
}

/// A tool acting as a signed-in identity: its id first, then its own fields.
fn as_identity(extra: Value, needs: &[&str]) -> Value {
    let mut props = json!({ "identity": { "type": "string", "description": "the identity's id" } });
    if let (Some(p), Some(e)) = (props.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    let mut required = vec!["identity"];
    required.extend(needs);
    obj(props, &required)
}

fn xy() -> Value {
    json!({ "type": "integer" })
}

/// One component of a composition, of the given kinds. Every field is
/// declared: a model that keeps to the schema cannot otherwise fill one in.
pub(super) fn component(kinds: &[&str]) -> Value {
    let cell = json!({ "type": ["string", "number"] });
    json!({ "type": "object", "properties": {
        "type": { "type": "string", "enum": kinds },
        "text": { "type": "string", "description": "heading, text" },
        "items": { "type": "array", "items": { "type": "string" }, "description": "list" },
        "columns": { "type": "array", "items": { "type": "string" }, "description": "table" },
        "rows": { "type": "array", "items": { "type": "array", "items": cell }, "description": "table: one list of cells per row, as many as columns" },
        "label": { "type": "string", "description": "stat, action: the button's words" }, "request": { "type": "string", "description": "action: the work a press asks for; it starts a new task and approves nothing" },
        "value": { "type": ["string", "number"], "description": "stat" },
        "unit": { "type": "string", "description": "stat, bar_chart" },
        "labels": { "type": "array", "items": { "type": "string" }, "description": "bar_chart, line_chart" },
        "values": { "type": "array", "items": { "type": "number" }, "description": "bar_chart: one per label" },
        "series": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" }, "values": { "type": "array", "items": { "type": "number" } } }, "required": ["name", "values"] }, "description": "line_chart: 1 to 6, one value per label each" },
        "places": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" }, "lat": { "type": "number" }, "lon": { "type": "number" }, "note": { "type": "string" } }, "required": ["name", "lat", "lon"] }, "description": "map" },
        "events": { "type": "array", "items": { "type": "object", "properties": { "when": { "type": "string" }, "label": { "type": "string" }, "note": { "type": "string" } }, "required": ["when", "label"] }, "description": "timeline, in order" },
        "options": { "type": "array", "items": { "type": "string" }, "description": "comparison: the 2 to 6 things compared" },
        "aspects": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" }, "values": { "type": "array", "items": cell }, "best": { "type": "integer" } }, "required": ["name", "values"] }, "description": "comparison: one value per option each; best is the index of the option that wins on it" },
        "code": { "type": "string", "description": "code" },
        "language": { "type": "string", "description": "code" },
        "file": { "type": "string", "description": "image, file: the name of a file you delivered" },
        "title": { "type": "string" },
        "caption": { "type": "string" }
    }, "required": ["type"] })
}

fn task_complete(d: &Describe) -> Value {
    obj(
        json!({
            "summary": { "type": "string", "description": d("task_complete.summary") },
            // Every component field is declared: a model that keeps to
            // the schema cannot otherwise fill one in.
            "deliverable": { "type": "array", "minItems": 1, "description": d("task_complete.deliverable"), "items": component(crate::compose::KINDS) },
            "spoken": { "type": "string", "description": d("task_complete.spoken") },
            "sources": { "type": "array", "description": d("task_complete.sources"), "items": obj(json!({ "claim": { "type": "string" }, "call": { "type": "string" } }), &["claim", "call"]) }
        }),
        &["deliverable", "summary"],
    )
}

fn knowledge_add(d: &Describe) -> Value {
    obj(
        json!({
            "title": { "type": "string" },
            "text": { "type": "string", "description": d("knowledge_add.text") },
            "citations": { "type": "array", "minItems": 1, "description": d("knowledge_add.citations"), "items": { "type": "object", "properties": {
                "source": { "type": "string" }, "quote": { "type": "string" }
            }, "required": ["source", "quote"] } },
            "value": { "type": "object", "description": d("knowledge_add.value"), "properties": {
                "key": { "type": "string" }, "type": { "type": "string", "enum": ["number", "boolean", "enum"] }, "options": { "type": "array", "items": { "type": "string" } }
            }, "required": ["key", "type"] },
            "propose": { "type": "boolean", "description": d("knowledge_add.propose") }
        }),
        &["title", "text", "citations"],
    )
}

pub(super) static DECLS: &[Decl] = &[
    Decl::tool("find_apps", APPS, Exec::Core(Op::FindApps), ALWAYS, |_| obj(json!({ "query": { "type": "string" } }), &[])),
    Decl::tool("app_details", APPS, Exec::Core(Op::AppDetails), ALWAYS, |_| obj(json!({ "name": { "type": "string" } }), &["name"])),
    Decl::tool("offer_app", APPS, Exec::Core(Op::OfferApp), ALWAYS, |_| obj(json!({ "name": { "type": "string" }, "why": { "type": "string" } }), &["name", "why"])),
    Decl::record("task_plan", ALWAYS, |_| {
        obj(
            json!({ "title": { "type": "string" }, "units": { "type": "array", "minItems": 1, "items": { "type": "object", "properties": {
                "id": { "type": "string" }, "goal": { "type": "string" }, "done_when": { "type": "string" },
                "status": { "type": "string", "enum": ["pending", "active", "done", "dropped"] }
            }, "required": ["id", "goal"] } } }),
            &["units"],
        )
    }),
    Decl::record("task_complete", ALWAYS, task_complete).doing("Finishing up"),
    Decl::record("task_fail", ALWAYS, |_| obj(json!({ "reason": { "type": "string" } }), &["reason"])),
    Decl::record("ask_principal", ALWAYS, |_| {
        obj(
            json!({
                "question": { "type": "string" },
                "options": { "type": "array", "items": { "type": "string" } },
                "operation_id": { "type": "string" },
                "work_id": { "type": "string" }
            }),
            &["question"],
        )
    }),
    Decl::record("propose_policy", ALWAYS, |_| obj(json!({ "layer": { "type": "string" }, "cedar": { "type": "string" }, "rationale": { "type": "string" } }), &["layer", "cedar", "rationale"])),
    Decl::record("end_schedule", ALWAYS, |_| obj(json!({ "reason": { "type": "string" } }), &["reason"])),
    Decl::record("wait_until", ALWAYS, |_| obj(json!({ "at": { "type": "string" }, "reason": { "type": "string" } }), &["at", "reason"])),
    Decl::record("notify", ALWAYS, |_| obj(json!({ "message": { "type": "string" } }), &["message"])),
    Decl::record("observe", ALWAYS, |_| obj(json!({ "what": { "type": "string" }, "why": { "type": "string" }, "evidence": { "type": "string" } }), &["what", "why", "evidence"])),
    Decl::record("interrupt", ALWAYS, |_| obj(json!({ "what": { "type": "string" }, "why": { "type": "string" } }), &["what", "why"])),
    Decl::tool("web_fetch", WEB, Exec::Core(Op::WebFetch), ALWAYS, |_| obj(json!({ "url": { "type": "string" } }), &["url"])).doing(PAGE_WORDS).web(WebRead::OpensUrl),
    // The sender's own List-Unsubscribe, read by the kernel through the
    // person's sign-in: a reversible write to the list's host. Offered
    // where the person's mail is read (`run::tool_catalog`).
    Decl::tool(crate::unsubscribe::TOOL, UNSUBSCRIBE, Exec::Core(Op::Unsubscribe), ALWAYS, |_| {
        obj(
            json!({
                "app": { "type": "string", "enum": crate::unsubscribe::MAIL_APPS, "description": "the mail app the message is in" },
                "message_id": { "type": "string", "description": "the message's id, as that app gave it" }
            }),
            &["app", "message_id"],
        )
    })
    .doing("Unsubscribing")
    .sender_header(),
    Decl::tool("memory_write", MEMORY, Exec::Core(Op::MemoryWrite), ALWAYS, |_| obj(json!({ "fact": { "type": "string" }, "topic": { "type": "string" } }), &["fact"])),
    // A remembered fact that is wrong or taken back, by the id shown with
    // it: into the person's trash, where they can restore it.
    Decl::tool("memory_forget", MEMORY, Exec::Core(Op::MemoryForget), ALWAYS, |_| obj(json!({ "id": { "type": "string" } }), &["id"])),
    // A fact about the person (or, for an owner or admin, the company) that
    // discovery noticed in their apps, for them to keep or call wrong: not
    // memory until kept. Offered to their discovery run alone
    // (`onboarding::placement`). A source is a mail, event or item read
    // (handle, quote) or a stated profile or settings field (profile, field,
    // quote).
    Decl::tool("notice_fact", MEMORY, Exec::Core(Op::NoticeFact), ALWAYS, |_| {
        obj(
            json!({
                "kind": { "type": "string", "enum": crate::onboarding::KINDS },
                "statement": { "type": "string" },
                "sources": { "type": "array", "minItems": 1, "items": noticed_source() }
            }),
            &["kind", "statement", "sources"],
        )
    }),
    // How the person works, as typed preference values (`scheduling::Proposed`),
    // from their calendar and settings: Keep writes them as their preferences.
    Decl::tool("notice_schedule", MEMORY, Exec::Core(Op::NoticeSchedule), ALWAYS, |_| {
        let window = obj(json!({ "rule": { "type": "string", "enum": ["prefer", "avoid", "never"] }, "start": { "type": "string" }, "end": { "type": "string" } }), &["rule", "start", "end"]);
        let days = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
        let scheduling = obj(
            json!({
                "meetings": { "type": "string", "enum": ["consolidate", "spread"] },
                "lunch": window,
                "focus": window,
                "no_meeting_day": obj(json!({ "rule": { "type": "string", "enum": ["prefer", "avoid", "never"] }, "day": { "type": "string", "enum": days } }), &["rule", "day"]),
                "buffer_minutes": { "type": "integer", "minimum": 0, "maximum": crate::scheduling::MAX_MEETING_BUFFER_MINUTES },
                "max_meetings_per_day": { "type": "integer", "minimum": 1, "maximum": crate::scheduling::MAX_MEETINGS_PER_DAY },
                "video": { "type": "string", "enum": ["google_meet", "zoom", "microsoft_teams", "none"] }
            }),
            &[],
        );
        obj(
            json!({
                "timezone": { "type": "string" },
                "working_hours": obj(json!({ "start": { "type": "string" }, "end": { "type": "string" } }), &["start", "end"]),
                "scheduling": scheduling,
                "sources": { "type": "array", "minItems": 1, "items": noticed_source() }
            }),
            &["sources"],
        )
    }),
    // The person's relationship memory (behavior spec, Per-user
    // relationship): their own notes, on the server, versioned.
    Decl::tool("relationship_note", MEMORY, Exec::Core(Op::Relationship), ALWAYS, |_| {
        obj(json!({ "action": { "type": "string", "enum": ["add", "change", "remove"] }, "note": { "type": "string" }, "text": { "type": "string" } }), &["action"])
    })
    .person_only(),
    // The person's disagreement log (behavior spec): theirs, on the server.
    Decl::tool("disagreement", MEMORY, Exec::Core(Op::Disagreement), ALWAYS, |_| {
        obj(
            json!({ "action": { "type": "string", "enum": ["record", "outcome"] }, "position": { "type": "string" }, "decision": { "type": "string" }, "id": { "type": "string" }, "outcome": { "type": "string" } }),
            &["action"],
        )
    })
    .person_only(),
    // The person's commitment ledger (#236): what they said they would
    // do, recorded from their words or what a run read; theirs. What
    // Magnus takes on is open work (`work`).
    Decl::tool("record_commitment", MEMORY, Exec::Core(Op::RecordCommitment), ALWAYS, |_| {
        obj(
            json!({
                "what": { "type": "string" }, "to": { "type": "string" },
                "by": { "type": "string" }, "quote": { "type": "string" }, "call": { "type": "string" }
            }),
            &["what", "quote"],
        )
    }),
    // Continuing work (open_work/command.rs): read, create, amend, link evidence, resolve.
    Decl::tool("work", MEMORY, Exec::Core(Op::Work), ALWAYS, |_| {
        obj(
            json!({
                "action": { "type": "string", "enum": ["read", "create", "amend", "link_evidence", "resolve", "spawn_branch", "complete_branch", "fail_branch"] },
                "id": { "type": "string" },
                "expected_revision": { "type": "integer" },
                "what": { "type": "string" },
                "goal_ref": { "type": "string" },
                "note": { "type": "string" },
                "evidence_refs": { "type": "array", "items": { "type": "string" } },
                "branch_id": { "type": "string" },
                "label": { "type": "string" },
                "prompt": { "type": "string" },
                "task_id": { "type": "string" },
                "run_id": { "type": "string" },
                "tools": { "type": "array", "items": { "type": "string" } },
                "budget_usd": { "type": "number" },
                "max_lineage_usd": { "type": "number" },
                "quiet": { "type": "boolean" },
                "reason": { "type": "string" }
            }),
            &["action"],
        )
    }),
    // Registered dependencies (open_work/command.rs + attention): event, instant, or alternatives.
    Decl::tool("attention", MEMORY, Exec::Core(Op::Attention), ALWAYS, |_| {
        obj(
            json!({
                "action": { "type": "string", "enum": ["read", "register", "amend", "cancel"] },
                "work_id": { "type": "string" },
                "branch_id": { "type": "string" },
                "wait_id": { "type": "string" },
                "source": {
                    "type": "object",
                    "properties": {
                        "app": { "type": "string" },
                        "thread": { "type": "string" },
                        "from": { "type": "string" }
                    }
                },
                "by": { "type": "string" }
            }),
            &["action"],
        )
    }),
    // Addressable evidence handles (evidence_handles.rs): immutable revision & bounded read.
    Decl::tool("evidence_locate", mine("memory", Risk::Read), Exec::Core(Op::EvidenceLocate), ALWAYS, |_| obj(json!({ "query": { "type": "string" } }), &[])),
    Decl::tool("evidence_read", mine("memory", Risk::Read), Exec::Core(Op::EvidenceRead), ALWAYS, |_| {
        obj(
            json!({
                "handle": { "type": "string" },
                "offset": { "type": "integer" },
                "limit": { "type": "integer" }
            }),
            &["handle"],
        )
    }),
    // Approved plans (staging/plan.rs): a send staged to go later, once
    // the person approves it.
    Decl::tool("plan_send", MEMORY, Exec::Core(Op::PlanSend), ALWAYS, |_| {
        obj(
            json!({
                "tool": { "type": "string", "description": "the send tool, as you would call it (gmail__send_message)" },
                "input": { "type": "object", "description": "that tool's input, exactly as it is to go" },
                "at": { "type": "string", "description": "when it goes: a time in RFC 3339, or today or tomorrow at a time such as 9am" },
                "unless_reply": { "type": "boolean", "description": "true when a reply on its thread, or from one of its recipients, first stops it" },
                "before_dispatch": { "type": "boolean", "description": "true when no reply may arrive before dispatch itself" },
                "thread": { "type": "string", "description": "the thread or conversation id a reply would come on" },
                "work": { "type": "string", "description": "explicit open-work item id, if linked" }
            }),
            &["tool", "input", "at"],
        )
    }),
    Decl::tool("update_commitment", MEMORY, Exec::Core(Op::UpdateCommitment), ALWAYS, |_| {
        obj(json!({ "id": { "type": "string" }, "status": { "type": "string", "enum": ["done", "released"] }, "note": { "type": "string" } }), &["id", "status"])
    }),
    // The org context bundle (org context build spec): reads carry the
    // taint their documents were written under; writes stay on the
    // server, versioned and reversible.
    Decl::tool("bundle_read", mine("bundle", Risk::Read), Exec::Core(Op::Bundle), ALWAYS, |_| obj(json!({ "path": { "type": "string" } }), &["path"])).taint(Taint::Returned),
    Decl::tool("bundle_search", mine("bundle", Risk::Read), Exec::Core(Op::Bundle), ALWAYS, |_| {
        obj(json!({ "query": { "type": "string" }, "kinds": { "type": "array", "items": { "type": "string" } }, "limit": { "type": "integer" } }), &["query"])
    })
    .taint(Taint::Returned),
    Decl::tool("bundle_write", mine("bundle", Risk::ReversibleWrite), Exec::Core(Op::Bundle), ALWAYS, |_| {
        obj(json!({ "path": { "type": "string" }, "frontmatter": { "type": "object" }, "body": { "type": "string" } }), &["path", "frontmatter", "body"])
    }),
    Decl::tool("memory_search", mine("memory", Risk::Read), Exec::Core(Op::MemorySearch), ALWAYS, |_| obj(json!({ "query": { "type": "string" } }), &["query"])).taint(Taint::Memory),
    // The company knowledge base. A search's result carries the taint of
    // what it returns; filing research changes nothing outside the server.
    Decl::tool("knowledge_search", mine("knowledge", Risk::Read), Exec::Core(Op::KnowledgeSearch), ALWAYS, |_| obj(json!({ "query": { "type": "string" } }), &["query"])).taint(Taint::Returned),
    Decl::tool("knowledge_add", mine("knowledge", Risk::ReversibleWrite), Exec::Core(Op::KnowledgeAdd), ALWAYS, knowledge_add),
    // A project's reference file, read when the work needs it (M2). Its
    // result carries the file's own taint; an upload is private and untrusted.
    Decl::tool("project_read", mine("library", Risk::Read), Exec::Core(Op::ProjectRead), ALWAYS, |_| {
        obj(json!({ "name": { "type": "string", "description": "the file's name, as the project lists it" } }), &["name"])
    })
    .taint(Taint::ProjectFile),
    Decl::tool("playbook_update", mine("playbook", Risk::ReversibleWrite), Exec::Core(Op::Playbook), ALWAYS, |_| {
        obj(
            json!({
                "op": { "type": "string", "enum": ["add", "edit", "retire"] },
                "item": { "type": "string", "description": "the item id, for edit and retire" },
                "text": { "type": "string" },
                "addresses": { "type": "string", "description": "the failure this item addresses" }
            }),
            &["op"],
        )
    }),
    Decl::tool("playbook_search", mine("playbook", Risk::Read), Exec::Core(Op::PlaybookSearch), ALWAYS, |_| {
        obj(json!({ "query": { "type": "string" } }), &["query"])
    })
    .taint(Taint::Returned),
    Decl::tool("commitments_search", mine("commitments", Risk::Read), Exec::Core(Op::CommitmentsSearch), ALWAYS, |_| {
        obj(json!({ "query": { "type": "string" } }), &["query"])
    })
    .taint(Taint::Returned),
    Decl::tool("web_search", WEB, Exec::Core(Op::WebSearch), SEARCH, |_| obj(json!({ "query": { "type": "string" } }), &["query"])).doing("Searching the web").web(WebRead::Query),
    Decl::tool("open_attachment", Class::new("sandbox", Risk::Sandbox, Label::UNTRUSTED, Audience::Private), Exec::Core(Op::Side), SANDBOX, |_| {
        obj(json!({ "name": attachment_name(), "command": { "type": "string", "description": "optional: a command to run on the file, which is at /workspace/inputs/attachment" } }), &["name"])
    }),
    Decl::tool("import_attachment", Class::new("sandbox", Risk::Sandbox, Label::UNTRUSTED, Audience::Private), Exec::Core(Op::Side), SANDBOX, |_| {
        obj(json!({ "name": attachment_name() }), &["name"])
    }),
    Decl::tool("start_sub_agent", IN_SANDBOX, Exec::Core(Op::Side), ALWAYS, |_| {
        obj(
            // No grant: a sub-agent works under its parent's (owner, 2026-11-10).
            json!({
                "goal": { "type": "string" },
                "tools": { "type": "array", "items": { "type": "string" } },
                "budget_share": { "type": "number" },
                "background": { "type": "boolean", "description": "optional: start concurrently and return immediately without blocking this reply" }
            }),
            &["goal"],
        )
    })
    .taint(Taint::Returned),
    Decl::tool("research_web", WEB, Exec::Core(Op::Side), ALWAYS, |_| {
        obj(
            json!({
                "query": { "type": "string", "description": "general public web search/research question without private data" },
                "goal": { "type": "string", "description": "optional: what specific public facts or URLs to return" }
            }),
            &["query"],
        )
    })
    .doing("Researching the web")
    .web(WebRead::Research)
    .taint(Taint::Returned),
    Decl::names("browser", Offer::Merged, super::actions::schema).doing(BROWSING),
    Decl::names("computer", Offer::Merged, super::actions::schema).doing(COMPUTER_WORDS),
    // Its actions are the person's computer's own tools, judged as each.
    Decl::names("their_computer", Offer::Merged, super::actions::schema).doing("Working on your computer"),
    Decl::tool("browser_navigate", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({ "url": { "type": "string" } }), &["url"])).doing(PAGE_WORDS).web(WebRead::OpensUrl),
    Decl::tool("browser_snapshot", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({}), &[])).doing(PAGE_WORDS).web(WebRead::OpenPage),
    Decl::tool("browser_click", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({ "target": target() }), &["target"])).doing(BROWSING),
    Decl::tool("browser_type", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| {
        obj(json!({ "target": target(), "text": { "type": "string" }, "submit": { "type": "boolean" } }), &["target", "text"])
    })
    .doing(BROWSING),
    Decl::tool("browser_select", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({ "target": target(), "value": { "type": "string" } }), &["target", "value"])).doing(BROWSING),
    Decl::tool("browser_scroll", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| {
        obj(json!({ "direction": { "type": "string", "enum": ["down", "up"] }, "amount": { "type": "integer", "minimum": 1, "maximum": 5000 } }), &["direction"])
    })
    .doing(BROWSING),
    Decl::tool("browser_key", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({ "key": { "type": "string" } }), &["key"])).doing(BROWSING),
    Decl::tool("browser_back", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({}), &[])).doing(BROWSING).web(WebRead::OpenPage),
    Decl::tool("browser_screenshot", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({}), &[])).doing(BROWSING).web(WebRead::Picture),
    Decl::tool("browser_network_log", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| {
        obj(json!({ "filter": { "type": "string" }, "limit": { "type": "integer", "minimum": 1, "maximum": 100 } }), &[])
    })
    .doing(BROWSING)
    .web(WebRead::OpenPage),
    Decl::tool("browser_downloads", BROWSE, Exec::Core(Op::Browser), BROWSER, |_| obj(json!({}), &[])).doing(BROWSING).web(WebRead::OpenPage),
    Decl::tool("browser_upload", BROWSE_ACT, Exec::Core(Op::Browser), BROWSER, |_| {
        obj(json!({ "target": target(), "path": { "type": "string" } }), &["target", "path"])
    })
    .doing(BROWSING),
    // As a person's signed-in identity: never a shared thread's.
    Decl::tool("browser_as_navigate", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({ "url": { "type": "string" } }), &["url"])).doing(BROWSING),
    Decl::tool("browser_as_snapshot", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({}), &[])).doing(BROWSING),
    Decl::tool("browser_as_click", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({ "target": target() }), &["target"])).doing(BROWSING),
    Decl::tool("browser_as_type", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| {
        as_identity(json!({ "target": target(), "text": { "type": "string" }, "submit": { "type": "boolean" } }), &["target", "text"])
    })
    .doing(BROWSING),
    Decl::tool("browser_as_select", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({ "target": target(), "value": { "type": "string" } }), &["target", "value"])).doing(BROWSING),
    Decl::tool("browser_as_scroll", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| {
        as_identity(json!({ "direction": { "type": "string", "enum": ["down", "up"] }, "amount": { "type": "integer", "minimum": 1, "maximum": 5000 } }), &["direction"])
    })
    .doing(BROWSING),
    Decl::tool("browser_as_key", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({ "key": { "type": "string" } }), &["key"])).doing(BROWSING),
    Decl::tool("browser_as_back", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({}), &[])).doing(BROWSING),
    Decl::tool("browser_as_screenshot", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({}), &[])).doing(BROWSING),
    Decl::tool("browser_as_network_log", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| {
        as_identity(json!({ "filter": { "type": "string" }, "limit": { "type": "integer", "minimum": 1, "maximum": 100 } }), &[])
    })
    .doing(BROWSING),
    Decl::tool("browser_as_downloads", AS_READ, Exec::Core(Op::Browser), COMPUTER, |_| as_identity(json!({}), &[])).doing(BROWSING),
    Decl::tool("browser_as_upload", AS_ACT, Exec::Core(Op::Browser), COMPUTER, |_| {
        as_identity(json!({ "target": target(), "path": { "type": "string" } }), &["target", "path"])
    })
    .doing(BROWSING),
    Decl::tool("browser_sign_in", mine("browser", Risk::ReversibleWrite), Exec::Core(Op::Browser), COMPUTER, |_| {
        obj(
            json!({
                "identity": { "type": "string", "description": "the identity's id" },
                "username_field": target(),
                "password_field": target(),
                "totp_field": target()
            }),
            &["identity"],
        )
    })
    .doing("Signing in"),
    Decl::tool(crate::computer::REQUEST_TOOL, mine("computer", Risk::Read), Exec::Core(Op::Computer), COMPUTER, crate::computer::request_schema).doing(COMPUTER_WORDS),
    Decl::tool(crate::computer::EXEC_TOOL, Class::new("computer", Risk::Sandbox, Label::UNTRUSTED, Audience::Private), Exec::Core(Op::Computer), COMPUTER, crate::computer::exec_schema).doing(COMPUTER_WORDS),
    Decl::tool(crate::computer::SKILL_TOOL, Class::new("computer", Risk::Sandbox, Label::UNTRUSTED, Audience::Private), Exec::Core(Op::Computer), SCREEN, crate::computer::skill_schema).doing(COMPUTER_WORDS),
    Decl::tool(crate::computer::INSTALL_TOOL, mine("computer", Risk::ReversibleWrite), Exec::Core(Op::Computer), COMPUTER, crate::computer::install_schema).doing(COMPUTER_WORDS),
    Decl::tool("add_computer_destination", Class::new("computer", Risk::ReversibleWrite, Label::PRINCIPAL, Audience::Public), Exec::Core(Op::Side), COMPUTER, |_| {
        obj(json!({ "host": { "type": "string" } }), &["host"])
    }),
    Decl::tool("computer_screenshot", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| obj(json!({}), &[])).doing(COMPUTER_WORDS),
    Decl::tool("computer_click", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| {
        obj(json!({ "x": xy(), "y": xy(), "button": { "type": "string", "enum": ["left", "right", "middle"] }, "double": { "type": "boolean" } }), &["x", "y"])
    })
    .doing(COMPUTER_WORDS),
    Decl::tool("computer_type", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| obj(json!({ "text": { "type": "string" } }), &["text"])).doing(COMPUTER_WORDS),
    Decl::tool("computer_key", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| obj(json!({ "keys": { "type": "string" } }), &["keys"])).doing(COMPUTER_WORDS),
    Decl::tool("computer_scroll", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| obj(json!({ "x": xy(), "y": xy(), "down": { "type": "integer" } }), &["x", "y", "down"])).doing(COMPUTER_WORDS),
    Decl::tool("computer_ui_tree", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| {
        obj(json!({ "max_nodes": { "type": "integer", "minimum": 1, "maximum": 500 } }), &[])
    })
    .doing(COMPUTER_WORDS),
    Decl::tool("computer_ui_act", ON_COMPUTER, Exec::Core(Op::Computer), SCREEN, |_| {
        obj(
            json!({
                "action": { "type": "string", "enum": ["click", "focus", "set_value", "select", "press_key"] },
                "node_ref": { "type": "string" },
                "text": { "type": "string" },
                "keys": { "type": "string" }
            }),
            &["action"],
        )
    })
    .doing(COMPUTER_WORDS),
    Decl::tool("deliver_file", IN_SANDBOX, Exec::Core(Op::DeliverFile), SANDBOX, |_| {
        obj(json!({ "path": { "type": "string" }, "name": { "type": "string" }, "from": { "type": "string", "enum": ["computer", "sandbox"] } }), &["path"])
    }),
    Decl::tool("sandbox_exec", IN_SANDBOX, Exec::Core(Op::SandboxExec), SANDBOX, |_| obj(json!({ "command": { "type": "string" }, "timeout_s": { "type": "integer" } }), &["command"])).doing(COMPUTER_WORDS),
    Decl::tool("sandbox_write_file", IN_SANDBOX, Exec::Core(Op::SandboxWrite), SANDBOX, |_| {
        obj(json!({ "path": { "type": "string" }, "content": { "type": "string" }, "base64": { "type": "boolean" } }), &["path", "content"])
    })
    .doing(COMPUTER_WORDS),
    Decl::tool("sandbox_read_file", IN_SANDBOX, Exec::Core(Op::SandboxRead), SANDBOX, |_| obj(json!({ "path": { "type": "string" } }), &["path"])).doing(COMPUTER_WORDS),
];
