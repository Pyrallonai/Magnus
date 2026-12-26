//! Sending a staged item: the staged action itself, performed through the
//! gate as an approved action is (decisions/2026-11-23-staged-sends-are-performed.md).
//!
//! Where it goes is read again first. Only when that is exactly what was
//! staged does the person's Send become a once approval for that very
//! action, and the action runs through `Kernel::execute`: its idempotency
//! key, intent, receipt and read-back are the boundary's own. A changed
//! draft (one added Bcc) is not sent: it is staged again, showing where it
//! would go now. When the person edits a provider-held `NativeDraft` in
//! Magnus before sending, `update_staged_draft` rewrites the draft through
//! the gate first and binds `item.hash` to the freshly read-back draft.

use super::{DestinationProvenance, StageMeta, StagedItem};
use crate::boundary::{idempotency_key, shown_hash, Action, Issuer, Shown};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// Why a staged item is staged again instead of sent.
const CHANGED: &str = "where it goes changed after it was staged";

/// What Send came to.
pub(crate) enum Sent {
    /// The action ran and its result was recorded as done.
    Done,
    /// Where it goes changed: not sent, staged again as this item.
    Changed(String),
    /// Not done, and why; the item stays open.
    NotDone(String),
}

/// Staged items being resolved now: one resolution at a time per item.
static RESOLVING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// The hold on one item's resolution, let go when dropped.
pub(crate) struct Claim(String);

impl Claim {
    /// The hold on `id`, unless another resolution has it.
    pub(crate) fn take(id: &str) -> Option<Claim> {
        let mut held = RESOLVING.lock().unwrap_or_else(|e| e.into_inner());
        held.insert(id.to_string()).then(|| Claim(id.to_string()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        RESOLVING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

impl Kernel {
    /// Rewrite a provider-held draft (`{app}__update_draft`) with the person's
    /// in-app edits through the gate, then re-read its destinations and update
    /// `item.shown`, `item.hash`, and `item.provenance`.
    pub(crate) async fn update_staged_draft(self: &Arc<Self>, item: &mut StagedItem, update_args: &Value, by: &str) -> Result<std::result::Result<(), String>> {
        if by != format!("person:{}", item.person) {
            return Err(anyhow!("only the person a staged item is for edits it"));
        }
        let run = self.read(|s| s.runs.get(&item.run).cloned()).ok_or_else(|| anyhow!("unknown run {}", item.run))?;
        let person = self.person(&run.person).ok_or_else(|| anyhow!("unknown person {}", run.person))?;
        let update_tool = format!("{}__update_draft", item.app);
        let Some(uf) = crate::boundary::facts(self, &update_tool) else {
            return Ok(Err(format!("{update_tool} is not a tool this server can use now")));
        };
        let step_id = new_id("stedit");
        let ua = Action { run: item.run.clone(), call_id: item.id.clone(), step_id: step_id.clone(), tool: update_tool.clone(), input: update_args.clone(), issuer: Issuer::Model };
        let uhash = shown_hash(&ua, None);
        let approval = Ev::Approval(crate::events::ApprovalPayload {
            id: new_id("appr"),
            item: item.id.clone(),
            person: item.person.clone(),
            task: item.task.clone(),
            tool: update_tool.clone(),
            input_hash: Some(uhash),
            scope: "once".into(),
            until: None,
            reason: Some("edited_staged_draft".into()),
            risk: Some(uf.risk.as_str().into()),
            destinations: None,
        });
        self.emit(by, approval).await?;
        let ukey = idempotency_key(&ua.run, &ua.step_id, &ua.tool);
        let uverdict = Box::pin(self.execute(ua)).await?;
        let ures = self.read(|s| s.runs.get(&item.run).and_then(|r| r.intents.get(&ukey)).and_then(|i| i.result.clone()));
        match (ures, uverdict) {
            (Some(r), _) if !r.is_error && r.status == "done" => {}
            (Some(r), _) => return Ok(Err(r.text)),
            (None, crate::boundary::Verdict::Done { text, .. }) => return Ok(Err(text)),
            (None, crate::boundary::Verdict::Suspended) => return Ok(Err("updating the draft waited before it could run".into())),
        }

        let Some(sf) = crate::boundary::facts(self, &item.tool) else {
            return Ok(Err(format!("{} is not a tool this server can use now", item.tool)));
        };
        let sa = Action { run: item.run.clone(), call_id: item.id.clone(), step_id: item.id.clone(), tool: item.tool.clone(), input: item.input.clone(), issuer: Issuer::Model };
        let shown = match self.read_destinations(&sa, &sf, &run, &person).await {
            Ok(s) => s,
            Err(why) => return Ok(Err(why)),
        };
        let dests = self.destinations_of(&sa, &sf, shown.as_ref());
        for d in dests {
            if !item.provenance.iter().any(|p| p.destination.eq_ignore_ascii_case(&d)) {
                item.provenance.push(DestinationProvenance { destination: d, source: "Edited by you before sending".into() });
            }
        }
        item.hash = Some(shown_hash(&sa, shown.as_ref()));
        item.shown = shown.as_ref().map(Shown::details);
        Ok(Ok(()))
    }

    /// Perform `item` for its person, who sent it (`by`).
    pub(crate) async fn send_staged(self: &Arc<Self>, item: &StagedItem, by: &str) -> Result<Sent> {
        if by != format!("person:{}", item.person) {
            return Err(anyhow!("only the person a staged item is for sends it"));
        }
        let run = self.read(|s| s.runs.get(&item.run).cloned()).ok_or_else(|| anyhow!("unknown run {}", item.run))?;
        let person = self.person(&run.person).ok_or_else(|| anyhow!("unknown person {}", run.person))?;
        let Some(f) = crate::boundary::facts(self, &item.tool) else {
            return Ok(Sent::NotDone(format!("{} is not a tool this server can use now", item.tool)));
        };
        // The item's id is the call and the step: one key, whatever happens.
        let a = Action { run: item.run.clone(), call_id: item.id.clone(), step_id: item.id.clone(), tool: item.tool.clone(), input: item.input.clone(), issuer: Issuer::Model };
        let shown = match self.read_destinations(&a, &f, &run, &person).await {
            Ok(s) => s,
            Err(why) => return Ok(Sent::NotDone(why)),
        };
        let hash = shown_hash(&a, shown.as_ref());
        let dests = self.destinations_of(&a, &f, shown.as_ref());
        if item.hash.as_deref() != Some(hash.as_str()) {
            let meta = StageMeta { kind: item.kind.clone(), dests: &dests, reason: CHANGED, plan: None };
            let again = self.stage_item(&a, &run, &f, shown.as_ref(), meta).await?;
            return Ok(Sent::Changed(again));
        }
        // The person's Send is their approval of exactly this action, once.
        let approval = Ev::Approval(crate::events::ApprovalPayload {
            id: new_id("appr"),
            item: item.id.clone(),
            person: item.person.clone(),
            task: item.task.clone(),
            tool: item.tool.clone(),
            input_hash: Some(hash),
            scope: "once".into(),
            until: None,
            reason: Some(crate::asks::NEW_DESTINATION.into()),
            risk: Some(f.risk.as_str().into()),
            destinations: Some(dests),
        });
        self.emit(by, approval).await?;
        let key = idempotency_key(&a.run, &a.step_id, &a.tool);
        let verdict = Box::pin(self.execute(a)).await?;
        let result = self.read(|s| s.runs.get(&item.run).and_then(|r| r.intents.get(&key)).and_then(|i| i.result.clone()));
        match (result, verdict) {
            (Some(r), _) if !r.is_error && r.status == "done" => Ok(Sent::Done),
            (Some(r), _) => Ok(Sent::NotDone(r.text)),
            (None, crate::boundary::Verdict::Done { text, .. }) => Ok(Sent::NotDone(text)),
            (None, crate::boundary::Verdict::Suspended) => Ok(Sent::NotDone("it waits for the person before it can go".into())),
        }
    }

    /// Perform `item` under a single-use kernel [`crate::boundary::DispatchBinding`]
    /// derived exclusively from an active [`super::EffectReservation`] (Revision 2 §1.3).
    /// No general `Ev::Approval` enters the approval pool; the reservation is
    /// rechecked and consumed atomically at the final boundary write before I/O.
    pub(crate) async fn send_staged_with_binding(self: &Arc<Self>, item: &StagedItem, by: &str, binding: crate::boundary::DispatchBinding) -> Result<Sent> {
        if by != format!("person:{}", item.person) {
            return Err(anyhow!("only the person a staged item is for sends it"));
        }
        let run = self.read(|s| s.runs.get(&item.run).cloned()).ok_or_else(|| anyhow!("unknown run {}", item.run))?;
        let person = self.person(&run.person).ok_or_else(|| anyhow!("unknown person {}", run.person))?;
        let Some(f) = crate::boundary::facts(self, &item.tool) else {
            return Ok(Sent::NotDone(format!("{} is not a tool this server can use now", item.tool)));
        };
        let a = Action { run: item.run.clone(), call_id: item.id.clone(), step_id: item.id.clone(), tool: item.tool.clone(), input: item.input.clone(), issuer: Issuer::Model };
        let bound_acct = if let Some(c) = &f.connector {
            match self.resolve_action_account(&run, c, &a.input, Some(&binding)) {
                Ok(acct) => Some(acct),
                Err((_, why)) => return Ok(Sent::NotDone(why)),
            }
        } else {
            None
        };
        let shown = match self.read_destinations_with_account(&a, &f, &run, &person, bound_acct.as_ref()).await {
            Ok(s) => s,
            Err(why) => return Ok(Sent::NotDone(why)),
        };
        let hash = shown_hash(&a, shown.as_ref());
        let dests = self.destinations_of(&a, &f, shown.as_ref());
        if item.hash.as_deref() != Some(hash.as_str()) {
            let meta = StageMeta { kind: item.kind.clone(), dests: &dests, reason: CHANGED, plan: None };
            let again = self.stage_item(&a, &run, &f, shown.as_ref(), meta).await?;
            return Ok(Sent::Changed(again));
        }
        let key = idempotency_key(&a.run, &a.step_id, &a.tool);
        let verdict = Box::pin(self.execute_with_binding(a, Some(binding))).await?;
        let result = self.read(|s| s.runs.get(&item.run).and_then(|r| r.intents.get(&key)).and_then(|i| i.result.clone()));
        match (result, verdict) {
            (Some(r), _) if !r.is_error && r.status == "done" => Ok(Sent::Done),
            (Some(r), _) => Ok(Sent::NotDone(r.text)),
            (None, crate::boundary::Verdict::Done { text, .. }) => Ok(Sent::NotDone(text)),
            (None, crate::boundary::Verdict::Suspended) => Ok(Sent::NotDone("it waits for the person before it can go".into())),
        }
    }
}
