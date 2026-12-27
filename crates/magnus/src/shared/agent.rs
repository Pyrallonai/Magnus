//! What a person's own agent is told and may read in a shared project: its
//! knowledge base, its files, and the apps it acts through. The team agent's
//! own runs are gone (2026-11-22-retire-team-agent-runs); the log keeps the
//! ones older releases recorded only as history.
use super::knowledge::{Entry, Weight};
use super::Workspace;
use crate::boundary::Action;
use crate::kernel::Kernel;
use crate::state::{Run, State};
use anyhow::{Context, Result};
use magnus_adapter_proto::ToolSpec;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// How many entries of a base one prompt carries.
const MAX_ENTRIES_SHOWN: usize = 200;
const CITE: &str = "When you rely on an entry, cite its id in square brackets.";

/// What carries out a workspace's tool (declared in `tool_registry`). The
/// team-agent-only tools went with its runs; what is left is the one a
/// person's own agent has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedOp {
    /// Reading a base its owner may.
    ReadKnowledge,
    /// Reading a shared file (`coedit::tool`).
    ReadFile,
    /// Proposing an edit to a co-edited file, with an ask's result.
    ProposeEdit,
    /// Making a new file for the project, with an ask's result or an answer.
    CreateFile,
    /// Policy-governed peer-to-peer handoff to a collaborator's Magnus.
    PeerRequest,
}

/// The workspace's tools, as `tool_registry` declares them.
pub(crate) use crate::tool_registry::SHARED_BUILTINS as BUILTINS;

/// Whether this is a workspace tool a person's own agent has too: every
/// one left is.
fn open_to_personal(tool: &str) -> bool {
    crate::tool_registry::shared_op(tool).is_some()
}

/// Whether an app acts through each person's own sign-in, rather than having
/// no credential or the organisation's key. A shared project's own sign-in
/// to such an app serves its members who have none (`shared::sign_in`).
pub(crate) fn signs_in_per_person(c: &crate::config::Connector) -> bool {
    c.credential.is_some() && c.auth.as_deref() == Some(crate::connectors::OAUTH)
}

pub(super) fn volume_dir(k: &Kernel, workspace: &str) -> PathBuf {
    k.cfg.server.state_dir.join("team").join(workspace).join("files")
}

pub(super) fn held_dir(k: &Kernel, workspace: &str, person: &str) -> PathBuf {
    k.cfg.server.state_dir.join("team").join(workspace).join("held").join(hex::encode(person.as_bytes()))
}

/// The bases a prompt carries, each listing the entries `shown` lets in and
/// ending with the cite instruction, and how many entries were left out.
fn knowledge_text(w: &Workspace, bases: &[(&str, Option<&str>)], shown: impl Fn(&Entry) -> bool) -> (String, usize) {
    let mut text = String::new();
    let mut left_out = 0usize;
    for (title, project) in bases {
        let entries = w.entries(*project);
        let clean: Vec<&Entry> = entries.iter().copied().filter(|e| shown(e)).collect();
        left_out += entries.len() - clean.len();
        if clean.is_empty() {
            continue;
        }
        text.push_str(&format!("\n\n{title}:\n"));
        for e in clean.into_iter().take(MAX_ENTRIES_SHOWN) {
            text.push_str(&e.line());
        }
    }
    if !text.is_empty() {
        text.push_str(&format!("\n{CITE}"));
    }
    (text, left_out)
}

/// The project whose channel `room` is, when both the person whose agent
/// works there and the person who asked may read it; projects are read only
/// by their people.
pub(super) fn ask_project(s: &State, workspace: &str, room: &str, person: &str, requester: &str) -> Option<String> {
    let w = s.shared.workspace(workspace)?;
    let p = w.channels.get(room)?.project.clone()?;
    (w.may_read(Some(&p), person) && w.may_read(Some(&p), requester)).then_some(p)
}

/// Whether the base of the project an ask in `room` is shown holds words
/// written by anyone but `person`: their agent then reads others' words.
pub(super) fn ask_base_from_others(s: &State, workspace: &str, room: &str, person: &str, requester: &str) -> bool {
    let Some(p) = ask_project(s, workspace, room, person, requester) else { return false };
    s.shared.workspace(workspace).is_some_and(|w| w.entries(Some(&p)).iter().any(|e| e.weight != Weight::Outside && super::owner::from_others(person, e.writers())))
}

/// Why this run may not use a workspace tool, if so: a base is read only by
/// someone in a workspace. The one rule both for what a run is offered and
/// what its call may do (`run::admission`).
pub(crate) fn refusal(s: &State, run: &Run, tool: &str) -> Option<String> {
    (open_to_personal(tool) && s.shared.of(&run.person).is_empty()).then(|| format!("{tool} reads a workspace's knowledge, and {} is in no workspace", run.person))
}

impl Kernel {
    /// What a run is told about its apps, and in a shared project's chat
    /// about the project.
    pub(crate) fn index_for(&self, run: &Run) -> Option<String> {
        let parts = [self.person(&run.person).and_then(|p| self.app_index(&p)), self.ask_knowledge(run), self.whisper_context(run)];
        let text = parts.into_iter().flatten().collect::<Vec<_>>().join("\n\n");
        (!text.is_empty()).then_some(text)
    }

    /// A person's own agent asked in a project's channel has that project's
    /// base, cited (2026-11-28-projects-without-hoops).
    /// Words from outside, and others' words in a run not already marked
    /// untrusted, are left to `team_read_knowledge`, which marks it.
    fn ask_knowledge(&self, run: &Run) -> Option<String> {
        self.read(|s| {
            let (workspace, room, requester) = s.shared.whisper_of(&run.task).map(|w| (w.workspace.as_str(), w.channel.as_str(), w.owner.as_str()))?;
            let w = s.shared.workspace(workspace)?;
            // The shared project's own base always, and a sub-project's when
            // the channel is tied to one (2026-11-28-projects-without-hoops).
            let p = ask_project(s, workspace, room, &run.person, requester);
            let mut bases = vec![("This shared project's knowledge base", None)];
            if let Some(p) = p.as_deref() {
                bases.push(("This sub-project's knowledge base", Some(p)));
            }
            let shown = |e: &Entry| e.weight != Weight::Outside && (run.untrusted || !super::owner::from_others(&run.person, e.writers()));
            let (listed, left_out) = knowledge_text(w, &bases, shown);
            let mut text = format!("You are working in the shared project \"{}\" (workspace \"{workspace}\").{listed}", w.name);
            if left_out > 0 {
                let noun = if left_out == 1 { "entry" } else { "entries" };
                let scope = p.as_deref().map(|p| format!(" and project \"{p}\"")).unwrap_or_default();
                text.push_str(&format!(
                    "\n({left_out} more {noun} in its base, from outside sources or other people; read them with team_read_knowledge, workspace \"{workspace}\"{scope}.)"
                ));
            }
            // The project's documents are made here, not in the person's own
            // apps, where its members could not open them.
            text.push_str(&format!(
                "\nIts files are its members': team_read_file opens one; team_create_file makes a new one every member can open and edit; team_propose_edit changes a co-edited one, made on the version you read. What you make or change goes into the project with your answer. Keep the project's documents here, never in your person's own apps. Use workspace \"{workspace}\"."
            ));
            Some(text)
        })
    }

    /// Clean always-on playbook items pinned to `run.config.playbook`, plus the
    /// pinned count of untrusted playbook items available via `playbook_search`.
    pub(crate) fn playbook_for(&self, run: &Run) -> (Vec<(String, String)>, usize) {
        self.read(|s| {
            let all = s.playbook_at(&run.person, run.config.playbook);
            let untrusted_count = all.iter().filter(|i| i.label.untrusted).count();
            let clean = all.into_iter().filter(|i| !i.label.untrusted).map(|i| (i.id.clone(), i.text.clone())).collect();
            (clean, untrusted_count)
        })
    }

    pub(crate) async fn shared_tool(self: &Arc<Self>, a: &Action) -> Result<(String, bool, Option<Value>)> {
        match crate::tool_registry::shared_op(&a.tool).with_context(|| format!("no executor for {}", a.tool))? {
            SharedOp::ReadKnowledge => self.read_shared_knowledge(a),
            SharedOp::ReadFile => self.read_shared_file(a).await,
            SharedOp::ProposeEdit => self.propose_shared_edit(a).await,
            SharedOp::CreateFile => self.create_shared_file(a).await,
            SharedOp::PeerRequest => self.peer_request_tool(a).await,
        }
    }

    /// A workspace's base, or one of its projects', open to whoever the agent acts for.
    fn read_shared_knowledge(&self, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let run = self.read(|s| s.runs.get(&a.run).cloned()).context("no such run")?;
        let ws = a.input["workspace"].as_str().context("workspace is required")?.to_string();
        let project = a.input["project"].as_str();
        let w = self.read(|s| s.shared.workspace(&ws).cloned());
        let Some(w) = w.filter(|w| w.may_read(project, &run.person)) else { return Ok(("there is no such knowledge base open to you".to_string(), true, None)) };
        let entries = w.entries(project);
        if entries.is_empty() {
            return Ok((
                "that knowledge base is empty".to_string(),
                false,
                Some(serde_json::json!({ "untrusted": false, "private": true, super::SOURCE_KEY: super::project_source(&ws) })),
            ));
        }
        let shown: Vec<_> = entries.into_iter().take(MAX_ENTRIES_SHOWN).collect();
        // From outside, or written by anyone but the reader: words that are not theirs.
        let outside = shown.iter().any(|e| e.weight == Weight::Outside);
        let untrusted = outside || super::owner::from_others(&run.person, shown.iter().flat_map(|e| e.writers()));
        // Which entries it returned, so removing one reaches it (`read_copies`).
        let read = shown.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        let lines: String = shown.into_iter().map(Entry::line).collect();
        Ok((
            format!("{lines}\n{CITE}"),
            false,
            Some(crate::read_copies::read_data(read, serde_json::json!({ "untrusted": untrusted, "private": true, super::SOURCE_KEY: super::project_source(&ws) }))),
        ))
    }
}

/// The workspace's tools, as the registry declares them.
pub(crate) fn shared_specs() -> Vec<ToolSpec> {
    crate::tool_registry::specs(|o| o == crate::tool_registry::Offer::Shared)
}
