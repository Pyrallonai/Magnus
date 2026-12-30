//! Draft-first staging for out-of-envelope stageable writes (v2 security architecture).
//!
//! Instead of blocking a run with a modal approval card when a stageable write
//! targets a destination outside the user's envelope (or is a cross-thread
//! reply to an untrusted sender), the kernel stages it as a draft/staged card:
//! - Rendered strictly from service read-back (`Shown`) and server-written
//!   sentences (`asks::sentence`), never a model-written summary (inv6).
//! - Carries destination provenance (where each recipient came from).
//! - Offers fixed kernel-defined scope grants on Send (`once` -> `recipient` -> `domain`).
//! - Tracks full lifecycle via `Ev::Staged(Change::Created | Change::Resolved)`,
//!   including external Gmail/Outlook draft send/delete reconciliation.

use crate::boundary::{Action, Facts, Shown};
use crate::envelope::Destination;
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::state::Run;
use crate::tools::Risk;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use condition::{
    evaluate as evaluate_condition, BoundSource, CommandReceipt, ConditionCommandBody, ConditionDecision, ConditionOp, ConditionSnapshot, CoverageProofV1, CutoffRule,
    DispatchAttempt, EffectReservation, PositiveReply, ReplyConditionV1, SourceObservation, UnknownReason,
};
#[cfg(test)]
pub(crate) use condition_eval::verify_dispatch_fence;
pub(crate) use condition_eval::verify_dispatch_fence_for_attempt;
pub use condition_routes::condition_route;
pub(crate) use grace::GraceCommandResult;
pub use grace::{grace_route, GraceCommandBody, GraceOp};
pub use plan::{plan_words, Plan, PlanHold};
pub use routes::{list_route, resolve_route, ResolveBody};
pub(crate) use send::StagedAuth;
pub(crate) use streaks::DEFAULT_SUGGESTED_GRACE_SECS;

mod condition;
mod condition_eval;
mod condition_routes;
mod grace;
#[cfg(test)]
mod grace_tests;
mod plan;
mod routes;
mod send;
#[cfg(test)]
mod send_tests;
#[cfg(test)]
mod staging_tests;
mod streaks;

/// What kind of message a staged item is. Every kind is held by Magnus:
/// nothing is created in the app until the person sends it, and then the
/// action itself runs through the gate
/// (decisions/2026-11-23-staged-sends-are-performed.md).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StageKind {
    /// A mail send (Gmail, Outlook), with the draft it sends when it names one.
    NativeDraft {
        #[serde(default)]
        draft_id: Option<String>,
    },
    /// A calendar event or invite.
    CalendarSilentEvent,
    /// A chat send or post (Slack, Google Chat).
    MagnusHeld,
}

/// Fixed scope steps offered by the kernel when a person sends a staged item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    Once,
    Recipient,
    Domain,
}

/// How a staged item closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Sent,
    Discarded,
    #[serde(alias = "send_edited")]
    Edited,
    SentExternally,
    DeletedExternally,
    /// A reply came first, so an approved plan did not go.
    Replied,
}

/// Where a staged action's destination came from, shown on the card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationProvenance {
    pub destination: String,
    pub source: String,
}

/// A staged action awaiting asynchronous human review.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StagedItem {
    pub id: String,
    pub run: String,
    pub task: String,
    pub person: String,
    pub tool: String,
    pub app: String,
    #[serde(default)]
    pub app_title: Option<String>,
    /// Originating connected account (`sam@work.com`, `eu-store.myshopify.com`, or slot name), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Written as `stage_kind`: carried in `Ev::Staged`, whose own tag is
    /// `kind`, a field of that name replaced the event's tag, and the event
    /// did not read back (`current_staged` reads those).
    #[serde(rename = "stage_kind")]
    pub kind: StageKind,
    /// Server-written sentence from structured fields; never model-written.
    /// Content, as the input is (`events::CONTENT`): gone once deleted.
    #[serde(default)]
    pub sentence: String,
    #[serde(default)]
    pub input: Value,
    /// Service read-back details (`Shown::details`), when available.
    #[serde(default)]
    pub shown: Option<Value>,
    #[serde(default)]
    pub provenance: Vec<DestinationProvenance>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub resolution: Option<Resolution>,
    #[serde(default)]
    pub grant_id: Option<String>,
    /// The approval hash of exactly what was staged (`boundary::shown_hash`):
    /// sending holds only for this, so a draft changed since (one added
    /// Bcc) is not sent. Absent on items staged before it was kept.
    #[serde(default)]
    pub hash: Option<String>,
    /// When it goes, for a send Magnus planned for later (`plan.rs`).
    #[serde(default)]
    pub plan: Option<Plan>,
    /// Monotonic revision of this staged item's conditional state.
    #[serde(default)]
    pub revision: u64,
    /// Bound reply condition for conditional planned sends (`ReplyConditionV1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<ReplyConditionV1>,
    /// Persisted unattended verification deadline (`ConditionBound` / `ConditionRenewed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_deadline: Option<DateTime<Utc>>,
    /// Active one-use dispatch reservation (`EffectReservationV1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation: Option<EffectReservation>,
    /// Most recent committed dispatch attempt (`DispatchAttemptV1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_attempt: Option<DispatchAttempt>,
    /// Idempotent command receipts keyed by `command_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub commands: BTreeMap<String, CommandReceipt>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    Created(Box<StagedItem>),
    Resolved {
        id: String,
        outcome: Resolution,
        by: String,
        #[serde(default)]
        grant_id: Option<String>,
    },
    /// The person approved a plan to go at its time, as it stands: with
    /// what they edited, when they did.
    Approved {
        id: String,
        by: String,
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        hash: Option<String>,
    },
    /// A plan that could not go at its time: back to the person as a plain staged send.
    /// Kept for unconditional plans and historical replay; conditional plans
    /// transition to `Held` instead.
    Unplanned {
        id: String,
    },
    /// A conditional plan whose automatic release was suspended (missing
    /// eligible source or verification deadline elapsed without a valid proof).
    /// Keeps the plan intact and visible, never converting it into plain
    /// unconditional send authority.
    Held {
        id: String,
        reason: String,
        held_at: DateTime<Utc>,
        deadline_at: DateTime<Utc>,
    },
    /// Companion event binding a [`ReplyConditionV1`] to a staged item and revision.
    ConditionBound {
        id: String,
        revision: u64,
        condition: Box<ReplyConditionV1>,
        deadline_at: DateTime<Utc>,
    },
    /// Renewed verification window started explicitly by the owner.
    ConditionRenewed {
        id: String,
        revision: u64,
        by: String,
        deadline_at: DateTime<Utc>,
        renewed_at: DateTime<Utc>,
    },
    /// One-use effect reservation binding a single bounded dispatch without
    /// inserting a general `Ev::Approval` into the approval pool.
    EffectReserved {
        id: String,
        reservation_id: String,
        operation_id: String,
        generation: u64,
        approval_revision: u64,
        by: String,
        reserved_at: DateTime<Utc>,
        #[serde(default)]
        unconditional: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mandate_rule_id: Option<String>,
    },
    /// Final boundary commit pairing an active reservation with its `Ev::Intent`.
    DispatchAttempted {
        id: String,
        reservation_id: String,
        operation_id: String,
        attempt_generation: u64,
        intent_key: String,
        at: DateTime<Utc>,
    },
    /// Explicit cancellation/invalidation of a pending reservation.
    ReservationCancelled {
        id: String,
        reservation_id: String,
        reason: String,
        at: DateTime<Utc>,
    },
    /// Recorded idempotent receipt for a `POST /v1/staged/{id}/condition` command.
    ConditionCommandRecorded {
        id: String,
        command_id: String,
        request_digest: String,
        receipt: Value,
    },
}

/// A created staged item as written before 2026-11-24: its `kind` field had
/// replaced the event's own tag, so the stored body's `kind` is the stage
/// kind's object. Read as the current form, under `stage_kind`.
pub fn current_staged(body: &Value) -> Option<Value> {
    if !body.get("kind")?.is_object() || body.get("change")?.as_str()? != "created" {
        return None;
    }
    let mut current = body.clone();
    current["stage_kind"] = body["kind"].clone();
    current["kind"] = Value::from("staged");
    Some(current)
}

#[derive(Clone, Debug, Default)]
pub struct Ledger {
    pub(super) items: BTreeMap<String, StagedItem>,
    /// Historical unresolved `Change::Unplanned` fallbacks replayed from old logs,
    /// quarantined until explicitly discarded or reconciled (Revision 2 §1.3).
    legacy_unplanned: std::collections::BTreeSet<String>,
    /// Actor that resolved each staged item (`person:...` vs `kernel:grace` / `kernel`).
    resolved_by: BTreeMap<String, String>,
    /// Timestamp when each staged item was resolved.
    resolved_at: BTreeMap<String, DateTime<Utc>>,
    /// Consecutive unedited `Resolution::Sent` approval streaks per `(person, app, tool, target)`.
    pub(super) streaks: streaks::StreakTracker,
}

impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.items.retain(|_, item| item.person != who.person && !who.runs.contains(&item.run));
        self.legacy_unplanned.retain(|id| self.items.contains_key(id));
        self.resolved_by.retain(|id, _| self.items.contains_key(id));
        self.resolved_at.retain(|id, _| self.items.contains_key(id));
        self.streaks.forget(who);
    }
}

impl Ledger {
    pub(crate) fn is_legacy_unplanned(&self, id: &str) -> bool {
        self.legacy_unplanned.contains(id)
    }

    pub(crate) fn resolved_by(&self, id: &str) -> Option<&str> {
        self.resolved_by.get(id).map(String::as_str)
    }

    pub(crate) fn resolved_at(&self, id: &str) -> Option<DateTime<Utc>> {
        self.resolved_at.get(id).copied()
    }

    pub(crate) fn has_active_grace_for_rule(&self, rule_id: &str, excluding_id: Option<&str>) -> bool {
        self.items.values().any(|i| {
            excluding_id != Some(i.id.as_str()) && i.resolution.is_none() && i.reservation.as_ref().is_some_and(|r| !r.cancelled && r.mandate_rule_id.as_deref() == Some(rule_id))
        })
    }

    pub fn apply(&mut self, c: &Change) {
        self.apply_at(Utc::now(), c);
    }

    pub fn apply_at(&mut self, at: DateTime<Utc>, c: &Change) {
        match c {
            Change::Created(item) => {
                self.items.insert(item.id.clone(), (**item).clone());
            }
            Change::Resolved { id, outcome, by, grant_id } => {
                self.legacy_unplanned.remove(id);
                self.resolved_by.insert(id.clone(), by.clone());
                self.resolved_at.insert(id.clone(), at);
                if let Some(item) = self.items.get_mut(id) {
                    item.resolution = Some(*outcome);
                    if grant_id.is_some() {
                        item.grant_id = grant_id.clone();
                    }
                    if let Some(resv) = item.reservation.as_mut() {
                        if !resv.consumed && !resv.cancelled {
                            resv.cancelled = true;
                            resv.cancel_reason = Some("staged_item_resolved".into());
                        }
                    }
                    let snapshot = item.clone();
                    self.streaks.record_resolution(&snapshot, *outcome, by);
                }
            }
            Change::Approved { id, by, input, hash } => {
                if let Some(item) = self.items.get_mut(id) {
                    if let Some(plan) = item.plan.as_mut() {
                        plan.approved_by = Some(by.clone());
                        item.revision = item.revision.saturating_add(1);
                        if let Some(input) = input {
                            item.input = input.clone();
                        }
                        if hash.is_some() {
                            item.hash = hash.clone();
                        }
                    }
                }
            }
            Change::Unplanned { id } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.plan = None;
                    if item.resolution.is_none() {
                        self.legacy_unplanned.insert(id.clone());
                    }
                }
            }
            Change::Held { id, reason, held_at, deadline_at } => {
                if let Some(item) = self.items.get_mut(id) {
                    if item.resolution.is_none() {
                        if let Some(plan) = item.plan.as_mut() {
                            plan.hold = Some(PlanHold { reason: reason.clone(), held_at: *held_at, deadline_at: *deadline_at });
                        }
                    }
                }
            }
            Change::ConditionBound { id, revision, condition, deadline_at } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.revision = item.revision.max(*revision);
                    item.condition = Some((**condition).clone());
                    item.condition_deadline = Some(*deadline_at);
                }
            }
            Change::ConditionRenewed { id, revision, deadline_at, .. } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.revision = item.revision.max(*revision);
                    item.condition_deadline = Some(*deadline_at);
                    if let Some(plan) = item.plan.as_mut() {
                        plan.hold = None;
                    }
                }
            }
            Change::EffectReserved { id, reservation_id, operation_id, generation, approval_revision, by, reserved_at, unconditional, dispatch_at, mandate_rule_id } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.revision = item.revision.max(*approval_revision);
                    item.reservation = Some(EffectReservation {
                        reservation_id: reservation_id.clone(),
                        operation_id: operation_id.clone(),
                        generation: *generation,
                        approval_revision: *approval_revision,
                        by: by.clone(),
                        reserved_at: *reserved_at,
                        unconditional: *unconditional,
                        consumed: false,
                        cancelled: false,
                        cancel_reason: None,
                        dispatch_at: *dispatch_at,
                        mandate_rule_id: mandate_rule_id.clone(),
                    });
                }
            }
            Change::DispatchAttempted { id, reservation_id, operation_id, attempt_generation, intent_key, at } => {
                if let Some(item) = self.items.get_mut(id) {
                    if let Some(resv) = item.reservation.as_mut() {
                        if resv.reservation_id == *reservation_id && resv.operation_id == *operation_id {
                            resv.consumed = true;
                        }
                    }
                    item.dispatch_attempt = Some(DispatchAttempt {
                        reservation_id: reservation_id.clone(),
                        operation_id: operation_id.clone(),
                        attempt_generation: *attempt_generation,
                        intent_key: intent_key.clone(),
                        at: *at,
                    });
                }
            }
            Change::ReservationCancelled { id, reservation_id, reason, .. } => {
                if let Some(item) = self.items.get_mut(id) {
                    if let Some(resv) = item.reservation.as_mut() {
                        if resv.reservation_id == *reservation_id {
                            resv.cancelled = true;
                            resv.cancel_reason = Some(reason.clone());
                        }
                    }
                }
            }
            Change::ConditionCommandRecorded { id, command_id, request_digest, receipt } => {
                if let Some(item) = self.items.get_mut(id) {
                    item.commands.insert(command_id.clone(), CommandReceipt { request_digest: request_digest.clone(), receipt: receipt.clone() });
                }
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&StagedItem> {
        self.items.get(id)
    }

    /// Whether `staged_id` holds an active, unconsumed, uncancelled reservation
    /// matching `(reservation_id, operation_id, generation)` for an unresolved item.
    pub fn has_active_reservation(&self, staged_id: &str, reservation_id: &str, operation_id: &str, generation: u64) -> bool {
        self.items.get(staged_id).is_some_and(|item| {
            item.resolution.is_none()
                && item
                    .reservation
                    .as_ref()
                    .is_some_and(|r| !r.consumed && !r.cancelled && r.reservation_id == reservation_id && r.operation_id == operation_id && r.generation == generation)
        })
    }

    /// Whether `staged_id` holds a consumed, uncancelled reservation matching
    /// `(reservation_id, operation_id, generation)` with a prior dispatch attempt
    /// eligible for an authorized recovery resend.
    pub fn has_resendable_reservation(&self, staged_id: &str, reservation_id: &str, operation_id: &str, generation: u64) -> bool {
        self.items.get(staged_id).is_some_and(|item| {
            item.resolution.is_none()
                && item
                    .reservation
                    .as_ref()
                    .is_some_and(|r| r.consumed && !r.cancelled && r.reservation_id == reservation_id && r.operation_id == operation_id && r.generation == generation)
                && item.dispatch_attempt.as_ref().is_some_and(|a| a.reservation_id == reservation_id && a.operation_id == operation_id)
        })
    }

    pub fn open_for(&self, person: &str) -> Vec<&StagedItem> {
        self.items.values().filter(|i| i.person == person && i.resolution.is_none()).collect()
    }

    /// Every staged item across all people (open and resolved).
    pub fn all(&self) -> impl Iterator<Item = &StagedItem> {
        self.items.values()
    }
}

/// Unstageable tool name substrings: permanent deletes, permission/visibility
/// changes, webhook/OAuth app creation, and VM destination additions always
/// require a modal approval card instead of staging.
const UNSTAGEABLE_SUBSTRINGS: [&str; 9] = ["delete", "remove", "destroy", "purge", "permission", "make_public", "add_member", "webhook", "add_computer_destination"];

/// App-name parts that make an app a calendar, checked before mail so an
/// Outlook calendar is a calendar.
const CALENDAR_APP_PARTS: [&str; 1] = ["calendar"];
/// App-name parts that make an app a mail app.
const MAIL_APP_PARTS: [&str; 3] = ["gmail", "outlook", "mail"];
/// App-name parts that make an app a chat app.
const CHAT_APP_PARTS: [&str; 3] = ["slack", "chat", "discord"];
/// Tool-name parts that make a mail or chat tool a send or a post.
const MESSAGE_SEND_PARTS: [&str; 4] = ["send", "post", "reply", "forward"];
/// Tool-name parts that make a calendar tool an event or invite others see.
const CALENDAR_SEND_PARTS: [&str; 2] = ["event", "invite"];
/// Tool-name parts for reversible work-connector writes (issues, PRs, docs, CRM)
/// that can be staged as Magnus-held review cards instead of blocking the run.
const WORK_WRITE_PARTS: [&str; 6] = ["create", "update", "comment", "edit", "assign", "transition"];
/// Built-in non-connector apps that are never staged as connector drafts.
const NON_CONNECTOR_APPS: [&str; 6] = ["browser", "local", "computer", "sandbox", "memory", "payments"];

/// Classify whether `(app, tool, risk)` can be staged asynchronously, or
/// `None` if it cannot. Stageable actions are mail, calendar, or chat
/// sends/posts and reversible work-connector writes (`create`, `update`,
/// `comment`, `edit`, `assign`, `transition`). Payments, deletes, ACL changes,
/// A2A, sign-ins, local commands, and VM host additions always keep modal
/// approval cards.
pub fn classify_stageable(app: &str, tool: &str, risk: Risk, input: &Value) -> Option<StageKind> {
    // A task for an outside agent asks: no draft of it can be held there.
    if risk == Risk::Financial || !risk.changes_state() || app == crate::a2a::APP {
        return None;
    }
    let lower = tool.to_ascii_lowercase();
    if UNSTAGEABLE_SUBSTRINGS.iter().any(|p| lower.contains(p)) {
        return None;
    }
    let app = app.to_ascii_lowercase();
    if NON_CONNECTOR_APPS.iter().any(|a| *a == app) {
        return None;
    }
    let remote = lower.split_once("__").map_or(lower.as_str(), |(_, r)| r);
    let has = |parts: &[&str], s: &str| parts.iter().any(|p| s.contains(p));
    let is_cal = has(&CALENDAR_APP_PARTS, &app) || remote.starts_with("calendar_");
    if is_cal {
        return has(&CALENDAR_SEND_PARTS, remote).then_some(StageKind::CalendarSilentEvent);
    }
    let is_mail = has(&MAIL_APP_PARTS, &app) || remote.starts_with("gmail_") || remote.starts_with("outlook_");
    if is_mail {
        if !has(&MESSAGE_SEND_PARTS, remote) {
            return None;
        }
        let draft_id = input["draft_id"].as_str().map(String::from);
        return Some(StageKind::NativeDraft { draft_id });
    }
    let is_chat = has(&CHAT_APP_PARTS, &app) || remote.starts_with("chat_");
    if is_chat {
        return has(&MESSAGE_SEND_PARTS, remote).then_some(StageKind::MagnusHeld);
    }
    if has(&MESSAGE_SEND_PARTS, remote) {
        return None;
    }
    (risk == Risk::ReversibleWrite && has(&WORK_WRITE_PARTS, remote)).then_some(StageKind::MagnusHeld)
}

/// Scope options the kernel offers when a user sends a staged item.
pub fn offered_scopes(dests: &[Destination]) -> Vec<GrantScope> {
    let mut scopes = vec![GrantScope::Once];
    if !dests.is_empty() {
        scopes.push(GrantScope::Recipient);
        if dests.iter().all(|d| matches!(d, Destination::Email { .. })) {
            scopes.push(GrantScope::Domain);
        }
    }
    scopes
}

pub(crate) struct StageMeta<'a> {
    pub kind: StageKind,
    pub dests: &'a [String],
    pub reason: &'a str,
    pub plan: Option<Plan>,
}

impl Kernel {
    /// Stage an out-of-envelope write as a draft/staged card so the run can
    /// continue without blocking on a modal approval.
    pub(crate) async fn stage_action(&self, a: &Action, run: &Run, f: &Facts, shown: Option<&Shown>, meta: StageMeta<'_>) -> Result<String> {
        let reason = meta.reason;
        let id = self.stage_item(a, run, f, shown, meta).await?;
        // Nothing exists in the app yet: the model is told it is held, never
        // that a draft was saved (decisions/2026-11-23-staged-sends-are-performed.md).
        Ok(format!(
            "Action {id} was not done: it is held for the person to review and send, because its destination is outside the current request's envelope ({reason}). Nothing went out, and nothing else waits on it."
        ))
    }

    /// Record a staged item; its id.
    pub(crate) async fn stage_item(&self, a: &Action, run: &Run, f: &Facts, shown: Option<&Shown>, meta: StageMeta<'_>) -> Result<String> {
        let id = new_id("staged");
        let title = f.connector.as_ref().and_then(|c| c.title.clone());
        let account = f.connector.as_ref().and_then(|c| self.resolve_account(run, c, Some(&a.input)).ok()).and_then(|account| self.slot_account_label(&f.app, &account));
        let sentence = crate::asks::sentence(&a.tool, &f.app, title.as_deref(), f.risk.as_str(), meta.dests);
        let provenance = meta.dests.iter().map(|d| DestinationProvenance { destination: d.clone(), source: meta.reason.to_string() }).collect();
        let item = StagedItem {
            id: id.clone(),
            run: a.run.clone(),
            task: run.task.clone(),
            person: run.person.clone(),
            tool: a.tool.clone(),
            app: f.app.clone(),
            app_title: title,
            account,
            kind: meta.kind.clone(),
            sentence,
            input: a.input.clone(),
            shown: shown.map(Shown::details),
            provenance,
            created_at: Utc::now(),
            resolution: None,
            grant_id: None,
            hash: Some(crate::boundary::shown_hash(a, shown)),
            plan: meta.plan,
            revision: 0,
            condition: None,
            condition_deadline: None,
            reservation: None,
            dispatch_attempt: None,
            commands: Default::default(),
        };
        self.emit("kernel", Ev::Staged(Change::Created(Box::new(item)))).await?;
        Ok(id)
    }
}
