//! Tools of several actions (decisions/2026-12-03-one-tool-per-kind-of-work.md).
//! The model is offered one tool for a kind of work (the person's tasks,
//! their schedules, a browser, the computer's screen) and names what to do
//! in `action`, and the person's own computer is one tool too. Each action
//! is a tool declared on its own, with its own
//! risk, label, executor and card words: `Call::of` reads a call as the
//! action's tool, so the boundary judges and records it as before.
//!
//! What a run is offered is worked out over the actions' tools, by the one
//! rule of what it may use, and then `merge`d: a run offers the actions it
//! may use, and none it may not.
use super::Describe;
use magnus_adapter_proto::ToolSpec;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// One tool of several actions.
pub(crate) struct Merged {
    pub name: &'static str,
    /// Each action, and the declared tool it is.
    pub actions: &'static [(&'static str, &'static str)],
    /// The actions taken as one of the person's signed-in identities, when
    /// the call names one in `identity`.
    pub signed_in: &'static [(&'static str, &'static str)],
}

/// The field a call names its action in.
const ACTION: &str = "action";
/// The field a call names a signed-in identity in.
const IDENTITY: &str = "identity";

pub(crate) static MERGED: &[Merged] = &[
    Merged { name: "tasks", actions: &[("create", "create_task"), ("list", "list_tasks"), ("get", "get_task"), ("cancel", "cancel_task")], signed_in: &[] },
    Merged {
        name: "schedules",
        actions: &[
            ("create", "create_schedule"),
            ("list", "list_schedules"),
            ("get", "get_schedule"),
            ("edit", "edit_schedule"),
            ("pause", "pause_schedule"),
            ("resume", "resume_schedule"),
            ("cancel", "cancel_schedule"),
        ],
        signed_in: &[],
    },
    Merged {
        name: "browser",
        actions: &[
            ("navigate", "browser_navigate"),
            ("snapshot", "browser_snapshot"),
            ("click", "browser_click"),
            ("type", "browser_type"),
            ("select", "browser_select"),
            ("scroll", "browser_scroll"),
            ("key", "browser_key"),
            ("back", "browser_back"),
            ("screenshot", "browser_screenshot"),
            ("network_log", "browser_network_log"),
            ("downloads", "browser_downloads"),
            ("upload", "browser_upload"),
        ],
        signed_in: &[
            ("navigate", "browser_as_navigate"),
            ("snapshot", "browser_as_snapshot"),
            ("click", "browser_as_click"),
            ("type", "browser_as_type"),
            ("select", "browser_as_select"),
            ("scroll", "browser_as_scroll"),
            ("key", "browser_as_key"),
            ("back", "browser_as_back"),
            ("screenshot", "browser_as_screenshot"),
            ("network_log", "browser_as_network_log"),
            ("downloads", "browser_as_downloads"),
            ("upload", "browser_as_upload"),
            ("sign_in", "browser_sign_in"),
        ],
    },
    Merged {
        name: "computer",
        actions: &[
            ("screenshot", "computer_screenshot"),
            ("click", "computer_click"),
            ("type", "computer_type"),
            ("key", "computer_key"),
            ("scroll", "computer_scroll"),
            ("ui_tree", "computer_ui_tree"),
            ("ui_act", "computer_ui_act"),
        ],
        signed_in: &[],
    },
    // Files Magnus writes and keeps for the person (`artifact`); edit is
    // `ui_edit`, which changes an answer's named block.
    Merged {
        name: "artifact",
        actions: &[
            ("create", "artifact_create"),
            ("update", "artifact_update"),
            ("edit", "ui_edit"),
            ("read", "artifact_read"),
            ("list", "artifact_list"),
            ("export", "artifact_export"),
            ("view", "artifact_view"),
        ],
        signed_in: &[],
    },
    // The person's own computer, offered once one is connected (`local.rs`).
    Merged {
        name: "their_computer",
        actions: &[
            ("read", "local_read_file"),
            ("write", "local_write_file"),
            ("edit", "local_edit_file"),
            ("delete", "local_delete"),
            ("run", "local_exec"),
            ("capture", "local_capture"),
            ("click", "local_click"),
            ("type", "local_type"),
            ("key", "local_key"),
            ("scroll", "local_scroll"),
        ],
        signed_in: &[],
    },
];

/// A tool of several actions' declared input: what it is offered with is
/// its actions' (`merge`).
pub(super) fn schema(_: &Describe) -> Value {
    crate::tools::obj(json!({ ACTION: { "type": "string" } }), &[ACTION])
}

/// The tool of several actions by this name.
pub(crate) fn merged(name: &str) -> Option<&'static Merged> {
    MERGED.iter().find(|m| m.name == name)
}

/// The tool of several actions `tool` is one action of.
pub(crate) fn merged_of(tool: &str) -> Option<&'static Merged> {
    MERGED.iter().find(|m| m.members().any(|(_, t, _)| t == tool))
}

impl Merged {
    /// The action's tool a call of this tool is, and its own input: the
    /// call's without `action`. None when it names no action the tool has.
    pub(super) fn resolve(&self, input: &Value) -> Option<(String, Value)> {
        let action = input[ACTION].as_str()?;
        let signed_in = input[IDENTITY].as_str().is_some_and(|i| !i.is_empty()) && !self.signed_in.is_empty();
        let table = if signed_in { self.signed_in } else { self.actions };
        let (_, tool) = table.iter().find(|(a, _)| *a == action)?;
        let mut own = input.clone();
        if let Some(o) = own.as_object_mut() {
            o.remove(ACTION);
        }
        Some((tool.to_string(), own))
    }

    /// What a call that names no action it has is told.
    pub(super) fn takes(&self) -> String {
        let words = |t: &[(&str, &str)]| t.iter().map(|(a, _)| *a).collect::<Vec<_>>().join(", ");
        let mut said = format!("{} takes {ACTION}, one of: {}, and that action's own fields.", self.name, words(self.actions));
        if !self.signed_in.is_empty() {
            said.push_str(&format!(" With {IDENTITY}, a signed-in identity's id, it acts as that identity: {}.", words(self.signed_in)));
        }
        said
    }

    /// Every action's tool, a signed-in identity's too.
    pub(crate) fn all_actions(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.members().map(|(_, t, _)| t)
    }

    /// Every action: its word, its tool, and whether it acts as a signed-in identity.
    fn members(&self) -> impl Iterator<Item = (&'static str, &'static str, bool)> + '_ {
        self.actions.iter().map(|&(a, t)| (a, t, false)).chain(self.signed_in.iter().map(|&(a, t)| (a, t, true)))
    }

    /// The tool, offering the actions whose tools' specs are in `of`: its
    /// description lists each with the fields it needs and its own
    /// description, and its input is every field any of them takes.
    fn spec(&self, of: &[ToolSpec], d: &Describe) -> Option<ToolSpec> {
        let mut words: Vec<&str> = vec![];
        let mut fields = Map::new();
        let mut lines = vec![d(self.name)];
        for (action, tool, as_identity) in self.members() {
            let Some(t) = of.iter().find(|t| t.name == tool) else { continue };
            if !words.contains(&action) {
                words.push(action);
            }
            if let Some(p) = t.input_schema["properties"].as_object() {
                for (k, v) in p {
                    fields.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            let needs: Vec<&str> = t.input_schema["required"].as_array().map(|r| r.iter().filter_map(Value::as_str).filter(|k| *k != IDENTITY).collect()).unwrap_or_default();
            let with = if as_identity { format!(", with {IDENTITY}") } else { String::new() };
            let needs = if needs.is_empty() { String::new() } else { format!(" ({})", needs.join(", ")) };
            lines.push(format!("- {action}{with}{needs}: {}", t.description));
        }
        if words.is_empty() {
            return None;
        }
        let mut props = Map::new();
        props.insert(ACTION.into(), json!({ "type": "string", "enum": words }));
        props.extend(fields);
        Some(ToolSpec { name: self.name.into(), description: lines.join("\n"), input_schema: crate::tools::obj(Value::Object(props), &[ACTION]) })
    }
}

/// `specs`, with the tools that are actions of one tool offered as that
/// tool, in the place of the first of them, with only those actions.
pub(crate) fn merge(specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    let desc = super::descriptions();
    let d = |n: &str| desc[n].as_str().unwrap_or_default().to_string();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    let mut out = Vec::with_capacity(specs.len());
    for t in &specs {
        match merged_of(&t.name) {
            None => out.push(t.clone()),
            Some(m) => {
                if done.insert(m.name) {
                    out.extend(m.spec(&specs, &d));
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
