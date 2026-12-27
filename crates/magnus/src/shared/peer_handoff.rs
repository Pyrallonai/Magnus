//! Policy-governed peer-to-peer Magnus handoffs (`peer_request`, Phase 3B).
//!
//! Lets one person's Magnus send a scoped request to a collaborator's Magnus
//! within a shared workspace where both are active members (`Role > Guest`).
//! - Never transfers credentials, private files, or the requester's transcript.
//! - Carries only the authenticated assignment text, `disclosure_scope`,
//!   optional `work_id`, and optional `deadline`.
//! - If the recipient has a live standing allow rule for `(connector="peer",
//!   tool="peer_request", destination=requester_id)`, their Magnus starts in
//!   the shared channel immediately (still subject to `post_check::checked_send`).
//! - Otherwise queues a 1-tap `peer_ask` Inbox card for the recipient.

use super::ask_peer::{peer_objective, PEER_ASK_ITEM};
use super::Role;
use crate::boundary::Action;
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::rules::Effect;
use anyhow::Result;
use chrono::Utc;
use serde_json::{json, Value};
use std::sync::Arc;

/// Maximum characters accepted in a `peer_request` body.
const MAX_PEER_REQUEST_CHARS: usize = 2000;

/// Allowed `disclosure_scope` values for peer-to-peer handoffs.
const DISCLOSURE_SCOPES: [&str; 2] = ["workspace_only", "summary_only"];

/// Whether `target_person` has a live standing allow rule permitting `requester`
/// to invoke `peer_request` automatically without a 1-tap Inbox ask.
pub(crate) fn has_standing_peer_rule(s: &crate::state::State, target_person: &str, requester: &str, workspace: &str) -> bool {
    let req_norm = requester.to_ascii_lowercase();
    let ws_norm = workspace.to_ascii_lowercase();
    s.rules.of(target_person).into_iter().any(|r| {
        r.live()
            && r.effect() == Effect::Allow
            && r.compiled.as_ref().is_some_and(|c| {
                c.connector == "peer" && c.tool == "peer_request" && c.destinations.iter().any(|d| d.eq_ignore_ascii_case(&req_norm) || d.eq_ignore_ascii_case(&ws_norm))
            })
    })
}

impl Kernel {
    /// Model capability `peer_request`: dispatch a policy-governed request from
    /// the current run's owner to a collaborator's Magnus in a shared workspace.
    pub(crate) async fn peer_request_tool(self: &Arc<Self>, a: &Action) -> Result<(String, bool, Option<Value>)> {
        let no = |why: String| Ok((format!("Peer request refused: {why}."), true, None));
        let Some(run) = self.read(|s| s.runs.get(&a.run).cloned()) else {
            return no("unknown run".into());
        };
        let Some(requester) = self.person(&run.person) else {
            return no("unknown requester".into());
        };
        let ws = a.input["workspace"].as_str().map(str::trim).unwrap_or_default();
        let to_person = a.input["to_person"].as_str().map(str::trim).unwrap_or_default();
        let raw_req = a.input["request"].as_str().map(str::trim).unwrap_or_default();
        if ws.is_empty() || to_person.is_empty() || raw_req.is_empty() {
            return no("workspace, to_person, and request are required".into());
        }
        if to_person == requester.id {
            return no("to_person must be another collaborator, not the requester".into());
        }
        if raw_req.chars().count() > MAX_PEER_REQUEST_CHARS {
            return no(format!("request exceeds {MAX_PEER_REQUEST_CHARS} characters"));
        }
        let disclosure_scope = a.input["disclosure_scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("workspace_only");
        if !DISCLOSURE_SCOPES.contains(&disclosure_scope) {
            return no(format!("disclosure_scope must be one of {}", DISCLOSURE_SCOPES.join(", ")));
        }
        let work_id = a.input["work_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let deadline = a.input["deadline"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let req_channel = a.input["channel"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);

        // Verify shared workspace membership (`Role > Guest`) for BOTH requester and target.
        let resolved = self.read(|s| {
            let w = s.shared.workspace(ws)?;
            let req_role = w.members.get(&requester.id).copied()?;
            let tgt_role = w.members.get(to_person).copied()?;
            if req_role <= Role::Guest || tgt_role <= Role::Guest {
                return None;
            }
            let chan = req_channel
                .as_deref()
                .filter(|c| w.channels.contains_key(*c) && w.sees(c, &requester.id) && w.sees(c, to_person))
                .map(String::from)
                .or_else(|| w.channels.keys().find(|c| w.sees(c, &requester.id) && w.sees(c, to_person)).cloned())?;
            let chan_name = w.channels.get(&chan).map_or_else(|| chan.clone(), |c| c.name.clone());
            let standing = has_standing_peer_rule(s, to_person, &requester.id, ws);
            Some((w.name.clone(), chan, chan_name, standing))
        });
        let Some((ws_name, channel, channel_name, standing)) = resolved else {
            return no(format!("both {} and {to_person} must be active members of workspace {ws} with a shared channel", requester.id));
        };
        if self.person(to_person).is_none() || self.read(|s| s.identity.is_turned_off(to_person)) {
            return no(format!("{to_person} is not an active person"));
        }

        let target_name = self.people().name(to_person);
        let scoped_request = format!("[disclosure_scope={disclosure_scope}{}]\n{raw_req}", deadline.as_deref().map(|d| format!("; deadline={d}")).unwrap_or_default());

        if standing {
            let objective = peer_objective(&requester.name, &scoped_request);
            let meta = super::PeerHandoffMeta { requester: requester.id.clone(), work_id: work_id.clone(), disclosure_scope: disclosure_scope.to_string() };
            let (task, peer_run) = match self.reply_in_room_peer(ws, &channel, to_person, &objective, None, Some(meta)).await {
                Ok(started) => started,
                Err(e) => return no(format!("could not start peer run: {e:#}")),
            };
            if let Some(ref wid) = work_id {
                self.record_peer_handoff_wake(&requester.id, wid, to_person, &task, "peer_started").await;
            }
            return Ok((
                format!(
                    "Peer request accepted under {target_name}'s standing rule in {ws_name} (#{channel_name}). Started task {task} on {target_name}'s Magnus (outbound-checked before posting)."
                ),
                false,
                Some(json!({
                    "mode": "standing_rule",
                    "workspace": ws,
                    "channel": channel,
                    "to_person": to_person,
                    "task": task,
                    "run": peer_run,
                    "work_id": work_id,
                    "disclosure_scope": disclosure_scope,
                })),
            ));
        }

        // Default fail-closed path: queue a 1-tap `peer_ask` card for the collaborator.
        let item_id = new_id("item");
        let actor = format!("person:{}", requester.id);
        let details = json!({
            "workspace": ws,
            "workspace_name": ws_name,
            "channel": channel,
            "channel_name": channel_name,
            "message": "",
            "thread": Value::Null,
            "asked_by": requester.id,
            "asked_by_name": requester.name,
            "text": scoped_request,
            "work_id": work_id,
            "disclosure_scope": disclosure_scope,
            "deadline": deadline,
        });
        self.emit(
            &actor,
            Ev::Item {
                id: item_id.clone(),
                item_kind: PEER_ASK_ITEM.into(),
                task: Some(run.task.clone()),
                run: Some(run.id.clone()),
                person: to_person.to_string(),
                summary: format!("{}'s Magnus asked your Magnus in #{}", requester.name, channel_name),
                details,
            },
        )
        .await?;
        Ok((
            format!(
                "Queued 1-tap peer request {item_id} for {target_name} in {ws_name} (#{channel_name}). Nothing ran on their Magnus yet; they can approve or decline in one tap."
            ),
            false,
            Some(json!({
                "mode": "queued_peer_ask",
                "item_id": item_id,
                "workspace": ws,
                "channel": channel,
                "to_person": to_person,
                "work_id": work_id,
                "disclosure_scope": disclosure_scope,
            })),
        ))
    }

    /// Record a durable attention delivery back to a requester's `open_work` item
    /// when a peer handoff starts, answers, or is declined.
    pub(crate) async fn record_peer_handoff_wake(&self, requester: &str, work_id: &str, peer_person: &str, ref_id: &str, cause: &str) {
        let belongs = self.read(|s| s.open_work.get(work_id).is_some_and(|i| i.person == requester && i.status.open()));
        if !belongs {
            return;
        }
        let link = crate::attention::DeliveryLink {
            link_id: new_id("lnk"),
            source_id: ref_id.to_string(),
            source_revision: format!("{cause}:{ref_id}"),
            target_id: work_id.to_string(),
            wait_generation: 0,
            target: None,
        };
        let _ = self
            .emit(
                "kernel",
                Ev::Attention(crate::attention::Change::DeliveryBatch {
                    v: 1,
                    batch_id: new_id("batch"),
                    owner: requester.to_string(),
                    audience: "private".into(),
                    binding_id: format!("peer:{peer_person}:{work_id}"),
                    cause: cause.to_string(),
                    eligible_at: Utc::now(),
                    links: vec![link],
                    ambient_count: 0,
                    source_refs: vec![ref_id.to_string()],
                }),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::compile;

    #[test]
    fn standing_peer_rule_matches_only_explicit_requester_or_workspace() {
        let mut s = crate::state::State::default();
        let c = compile("dana", "peer", "peer_request", &["alice".into()], false, Effect::Allow).unwrap();
        s.rules.apply(&crate::rules::Change::Proposed { id: "r_peer".into(), person: "dana".into(), compiled: Some(c), words: None });
        s.rules.apply(&crate::rules::Change::Accepted { id: "r_peer".into() });
        assert!(has_standing_peer_rule(&s, "dana", "alice", "ws_1"));
        assert!(!has_standing_peer_rule(&s, "dana", "bob", "ws_1"));
        assert!(!has_standing_peer_rule(&s, "alice", "dana", "ws_1"));
    }
}
