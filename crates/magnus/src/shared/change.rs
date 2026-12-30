//! Shared project log change variants and payload types.

use super::knowledge::{Entry, Project};
use super::{chat, coedit, Role};
use serde::{Deserialize, Serialize};

/// One change to a workspace. A retired form keeps its reader here.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    Created {
        workspace: String,
        #[serde(default)]
        name: String,
        owner: String,
    },
    Deleted {
        workspace: String,
    },
    Member {
        workspace: String,
        person: String,
        role: Role,
    },
    Removed {
        workspace: String,
        person: String,
    },
    Channel {
        workspace: String,
        channel: String,
        #[serde(default)]
        name: String,
    },
    Message {
        workspace: String,
        channel: String,
        #[serde(default)]
        message: Message,
    },
    /// An app granted to the workspace, for these roles. Empty takes it away.
    Connector {
        workspace: String,
        app: String,
        #[serde(deserialize_with = "super::role::connector_roles")]
        roles: Vec<Role>,
    },
    /// A request the retired team agent took on, as older releases recorded
    /// it, and the channel as it then stood.
    Run {
        workspace: String,
        channel: String,
        thread: Option<String>,
        task: String,
        requester: String,
        #[serde(default)]
        history: String,
        /// A sub-agent's: it works in the thread and does not answer there.
        #[serde(default)]
        sub: bool,
        /// A guest's words are among what it was given.
        #[serde(default)]
        outside: bool,
    },
    File {
        workspace: String,
        #[serde(default)]
        file: File,
    },
    FileRemoved {
        workspace: String,
        #[serde(default)]
        name: String,
    },
    /// A file built from the requester's own data, kept back from the volume.
    Held {
        workspace: String,
        person: String,
        #[serde(default)]
        file: File,
    },
    /// The person shared it, or threw it away.
    Released {
        workspace: String,
        person: String,
        #[serde(default)]
        name: String,
    },
    /// Retired for `Entry`; old ones read as workspace-level entries.
    Fact {
        workspace: String,
        id: String,
        #[serde(default)]
        text: String,
        by: String,
    },
    FactRemoved {
        workspace: String,
        id: String,
    },
    /// The most any member's own computer may be set to while in this workspace.
    LocalCeiling {
        workspace: String,
        mode: crate::local::Mode,
    },
    /// Retired by spec rev 140, where only the person who asked answers an
    /// ask: it named who else answered asks that used a workspace resource.
    /// An old log still holds it, and it is read and changes nothing.
    Approvers {
        workspace: String,
        resource: String,
        people: Vec<String>,
    },
    Note {
        workspace: String,
        task: String,
        #[serde(default)]
        note: Note,
    },
    Project {
        workspace: String,
        id: String,
        #[serde(default)]
        def: Project,
    },
    /// An admin deleted it with the person who owned it (Admin, People).
    ProjectRemoved {
        workspace: String,
        id: String,
    },
    ChannelProject {
        workspace: String,
        channel: String,
        project: Option<String>,
    },
    /// An entry as it now stands: written, corrected, flagged or retired.
    Entry {
        workspace: String,
        id: String,
        #[serde(default)]
        entry: Entry,
    },
    EntryRemoved {
        workspace: String,
        id: String,
    },
    Whisper {
        workspace: String,
        channel: String,
        thread: Option<String>,
        task: String,
        owner: String,
        #[serde(default)]
        history: String,
    },
    WhisperShared {
        workspace: String,
        task: String,
    },
    /// A shared chat's answer posts itself once its run ends and the checks
    /// let it, rather than waiting for its asker: what is resumed after the
    /// server starts again.
    AnswerAwaited {
        workspace: String,
        task: String,
    },
    /// A shared chat's answer stayed with its asker, and why.
    AnswerHeld {
        workspace: String,
        task: String,
        #[serde(default)]
        why: String,
    },
    /// Durable binding from a peer-handoff task to its requester, linked open-work
    /// objective/branch, optional deadline, and disclosure_scope (`workspace_only` | `summary_only`).
    PeerHandoffBound {
        workspace: String,
        task: String,
        requester: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_id: Option<String>,
        disclosure_scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// A person's own chat (`thread`) was shared: its words were posted in
    /// `channel`, and it left their own list. `alone`: shared on its own, in
    /// a shared space made for it, which only its owner opens to more people
    /// (decisions/2026-11-28-share-a-chat.md).
    ChatShared {
        workspace: String,
        channel: String,
        person: String,
        thread: String,
        #[serde(default)]
        alone: bool,
    },
    Routine {
        workspace: String,
        id: String,
        #[serde(default)]
        routine: Routine,
    },
    RoutineRemoved {
        workspace: String,
        id: String,
    },
    RoutineRan {
        workspace: String,
        id: String,
        task: String,
        at: chrono::DateTime<chrono::Utc>,
    },
    /// A routine's firing could not start its run, and why: its admin is told (`routines`).
    RoutineFailed {
        workspace: String,
        id: String,
        error: String,
        at: chrono::DateTime<chrono::Utc>,
    },
    /// A routine's firing started nothing, because its last run was still open.
    RoutineSkipped {
        workspace: String,
        id: String,
        task: String,
        reason: String,
        at: chrono::DateTime<chrono::Utc>,
    },
    /// Too many of a routine's firings in a row failed: it starts no more until it is changed or removed.
    RoutineStopped {
        workspace: String,
        id: String,
        reason: String,
        at: chrono::DateTime<chrono::Utc>,
    },
    /// Messaging, the board, invites and per-channel settings: see `chat`.
    Chat {
        workspace: String,
        #[serde(default)]
        chat: chat::Chat,
    },
    /// A role older releases kept, which a Magnus admin gave someone so
    /// they could start shared projects. Read, and changes nothing: anyone
    /// starts one now, and owns what they share.
    TeamAdmin {
        person: String,
        on: bool,
    },
    /// Once, in older releases: everyone who then owned a shared project
    /// was given that role. Read, and changes nothing.
    TeamAdminsSeeded {
        people: Vec<String>,
    },
    /// A shared project's new name (2026-11-28-projects-without-hoops).
    Renamed {
        workspace: String,
        #[serde(default)]
        name: String,
    },
    /// Shared project instructions (mirrors personal Project::instructions).
    Instructions {
        workspace: String,
        #[serde(default)]
        text: Option<String>,
        by: String,
    },
    /// A co-edited file's history: see `coedit`. Everything but the
    /// workspace is content, its people included.
    Coedit {
        workspace: String,
        #[serde(default)]
        coedit: coedit::Step,
    },
}

/// Scratch for one request: never a fact, and gone when the task is over.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Note {
    pub id: String,
    pub text: String,
    pub by: String,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Message {
    pub id: String,
    pub sender: String,
    pub text: String,
    #[serde(default)]
    pub thread: Option<String>,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct File {
    pub name: String,
    pub size: u64,
    /// The member it was made for or by; no one for a co-edited file,
    /// which is the project's.
    pub by: String,
    /// Shared to co-edit (`coedit`), not as a copy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub coedit: bool,
}

/// A run an older release recorded in a shared thread (`Change::Run`): none
/// is made now, and these keep their workspace and channel for spend,
/// erasure and the history views.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RecordedRun {
    pub workspace: String,
    pub channel: String,
    pub thread: Option<String>,
    pub task: String,
    pub requester: String,
    pub history: String,
    pub sub: bool,
    pub outside: bool,
}

impl From<RecordedRun> for Change {
    fn from(t: RecordedRun) -> Change {
        Change::Run { workspace: t.workspace, channel: t.channel, thread: t.thread, task: t.task, requester: t.requester, history: t.history, sub: t.sub, outside: t.outside }
    }
}

/// Retired shared-workspace routine payload (`Change::Routine`), kept as an
/// append-only serde reader so older event logs replay cleanly.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Routine {
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub every_hours: i64,
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub last_at: Option<chrono::DateTime<chrono::Utc>>,
}
