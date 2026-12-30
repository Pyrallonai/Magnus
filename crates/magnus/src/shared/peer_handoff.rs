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

/// Standing peer-rule decision for `target_person` receiving `peer_request` from `requester` in `workspace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PeerRuleVerdict {
    Blocked(String),
    AskFirst,
    AllowRule(String),
}

fn rule_matches_peer_source(c: &crate::rules::Compiled, requester: &str, workspace: &str) -> bool {
    if c.connector != "peer" {
        return false;
    }
    if !c.tool.is_empty() && c.tool != "peer_request" && c.tool != crate::rules::REVERSIBLE_TOOLS_WILDCARD {
        return false;
    }
    if c.destinations.is_empty() {
        return c.effect != Effect::Allow;
    }
    c.destinations.iter().any(|d| {
        d.eq_ignore_ascii_case(requester)
            || d.eq_ignore_ascii_case(workspace)
            || crate::rule_patterns::compiled_destinations_match(std::slice::from_ref(d), c.effect, requester)
            || crate::rule_patterns::compiled_destinations_match(std::slice::from_ref(d), c.effect, workspace)
    })
}

/// Evaluate Cedar policy layers + `Block > Ask > Allow` precedence over `rules` for `target_person`.
pub(crate) fn evaluate_peer_rules(
    policies: &std::collections::BTreeMap<String, String>,
    target: &crate::config::Person,
    rules: &[crate::rules::Rule],
    requester: &str,
    workspace: &str,
) -> PeerRuleVerdict {
    let tool_facts = crate::policy::ToolFacts { name: "peer_request", app: "peer", risk: crate::tools::Risk::ReversibleWrite, audience: crate::tools::Audience::Internal };
    match crate::policy::decide(policies, target, None, &tool_facts, true, true) {
        Ok(crate::policy::Outcome::Deny { reason, .. }) => return PeerRuleVerdict::Blocked(reason),
        Err(e) => return PeerRuleVerdict::Blocked(format!("policy evaluation error: {e}")),
        Ok(crate::policy::Outcome::Allow { .. } | crate::policy::Outcome::Ask { .. }) => {}
    }

    let req_norm = requester.to_ascii_lowercase();
    let ws_norm = workspace.to_ascii_lowercase();
    let mut matching_allow: Option<String> = None;
    let mut has_ask = false;

    for r in rules.iter().filter(|r| r.live()) {
        let Some(c) = r.compiled.as_ref() else { continue };
        if !rule_matches_peer_source(c, &req_norm, &ws_norm) {
            continue;
        }
        match r.effect() {
            Effect::Block => return PeerRuleVerdict::Blocked(format!("blocked by standing rule {}", r.id)),
            Effect::Ask => has_ask = true,
            Effect::Allow => {
                if crate::rule_mandates::tier_permits_auto_allow(c, crate::tools::Risk::ReversibleWrite) && matching_allow.is_none() {
                    matching_allow = Some(r.id.clone());
                }
            }
        }
    }

    if has_ask {
        return PeerRuleVerdict::AskFirst;
    }
    match matching_allow {
        Some(rule_id) => PeerRuleVerdict::AllowRule(rule_id),
        None => PeerRuleVerdict::AskFirst,
    }
}

#[cfg(test)]
pub(crate) fn has_standing_peer_rule(s: &crate::state::State, target_person: &str, requester: &str, workspace: &str) -> bool {
    let person: crate::config::Person = serde_json::from_value(json!({ "id": target_person, "groups": [] })).unwrap_or_else(|_| unreachable!());
    let rules = s.rules.of(target_person);
    matches!(evaluate_peer_rules(s.org.policies(), &person, &rules, requester, workspace), PeerRuleVerdict::AllowRule(_))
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
        let explicit_branch_id = a.input["branch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let raw_deadline = a.input["deadline"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let now = Utc::now();
        let parsed_deadline: Option<chrono::DateTime<Utc>> = match raw_deadline.as_deref() {
            None => None,
            Some(raw) => {
                let dt = if let Ok(rfc) = chrono::DateTime::parse_from_rfc3339(raw) {
                    Some(rfc.with_timezone(&Utc))
                } else {
                    let zone = self.read(|s| s.identity.zone(&requester.id));
                    crate::commitments::parse_by_in_zone(raw, zone, now).ok().flatten().and_then(|by| crate::commitments::due(&by, zone))
                };
                let Some(dt) = dt else {
                    return no("deadline must be a valid RFC 3339 timestamp or date/time".into());
                };
                if dt <= now {
                    return no("deadline must be in the future".into());
                }
                Some(dt)
            }
        };
        let deadline = parsed_deadline.map(|d| d.to_rfc3339());
        let req_channel = a.input["channel"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);

        let Some(target_person_cfg) = self.person(to_person) else {
            return no(format!("{to_person} is not an active person"));
        };
        if self.read(|s| s.identity.is_turned_off(to_person)) {
            return no(format!("{to_person} is not an active person"));
        }

        // Verify shared workspace membership (`Role > Guest`) for BOTH requester and target.
        let target_rules = self.rules_for(to_person);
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
            let verdict = evaluate_peer_rules(s.org.policies(), &target_person_cfg, &target_rules, &requester.id, ws);
            let branch_id = work_id.as_deref().and_then(|wid| {
                let item = s.open_work.get(wid).filter(|i| i.person == requester.id && i.status.open())?;
                explicit_branch_id
                    .clone()
                    .filter(|bid| item.branches.iter().any(|b| b.branch_id == *bid && b.status.open()))
                    .or_else(|| item.branches.iter().find(|b| b.status.open() && b.run_id.as_deref() == Some(run.id.as_str())).map(|b| b.branch_id.clone()))
            });
            Some((w.name.clone(), chan, chan_name, verdict, branch_id))
        });
        let Some((ws_name, channel, channel_name, verdict, branch_id)) = resolved else {
            return no(format!("both {} and {to_person} must be active members of workspace {ws} with a shared channel", requester.id));
        };
        let standing_rule_id = match verdict {
            PeerRuleVerdict::Blocked(reason) => return no(reason),
            PeerRuleVerdict::AllowRule(rid) => Some(rid),
            PeerRuleVerdict::AskFirst => None,
        };

        let target_name = self.people().name(to_person);
        let scoped_request = format!("[disclosure_scope={disclosure_scope}{}]\n{raw_req}", deadline.as_deref().map(|d| format!("; deadline={d}")).unwrap_or_default());

        if let (Some(wid), Some(bid)) = (work_id.as_deref(), branch_id.as_deref()) {
            self.set_peer_branch_waiting(&requester.id, wid, bid, &a.call_id, true).await;
        }

        if let Some(rule_id) = standing_rule_id {
            let objective = peer_objective(&requester.name, &scoped_request);
            let meta = super::PeerHandoffMeta {
                requester: requester.id.clone(),
                work_id: work_id.clone(),
                branch_id: branch_id.clone(),
                disclosure_scope: disclosure_scope.to_string(),
                deadline: parsed_deadline,
            };
            let (task, peer_run) = match self.reply_in_room_peer(ws, &channel, to_person, &objective, None, Some(meta)).await {
                Ok(started) => started,
                Err(e) => return no(format!("could not start peer run: {e:#}")),
            };
            let _ = self.emit("kernel", Ev::Rule(crate::rules::Change::Used { id: rule_id, run: a.run.clone(), call_id: a.call_id.clone() })).await;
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
                    "branch_id": branch_id,
                    "disclosure_scope": disclosure_scope,
                    "deadline": deadline,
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
            "branch_id": branch_id,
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
                "branch_id": branch_id,
                "disclosure_scope": disclosure_scope,
                "deadline": deadline,
            })),
        ))
    }

    async fn set_peer_branch_waiting(&self, owner: &str, work_id: &str, branch_id: &str, key: &str, waiting: bool) {
        let owner_s = owner.to_string();
        let wid = work_id.to_string();
        let bid = branch_id.to_string();
        let cmd_id = format!("peer_branch_wait:{key}:{bid}:{waiting}");
        let digest = format!("peer_wait:{wid}:{bid}:{waiting}");
        let _ = self
            .try_emit_all::<(), ()>(move |s| {
                let Some(item) = s.open_work.get(&wid) else {
                    return crate::kernel::CheckedPlan::Replay(());
                };
                if item.person != owner_s || !item.status.open() || !item.branches.iter().any(|b| b.branch_id == bid && b.status.open()) {
                    return crate::kernel::CheckedPlan::Replay(());
                }
                let next_rev = item.revision.saturating_add(1);
                let ev = Ev::OpenWork(crate::open_work::Change::CommandApplied(Box::new(crate::open_work::CommandApplied {
                    v: 1,
                    id: wid.clone(),
                    person: owner_s.clone(),
                    run: None,
                    command_id: cmd_id.clone(),
                    command_digest: digest.clone(),
                    expected_revision: item.revision,
                    resulting_revision: next_rev,
                    operation: crate::open_work::WorkOp::SetBranchWaiting { branch_id: bid.clone(), waiting },
                    what: String::new(),
                    waiting_from: String::new(),
                    note: String::new(),
                    reason: String::new(),
                    blocker_summary: String::new(),
                })));
                crate::kernel::CheckedPlan::Emit(vec![("kernel".into(), ev)], ())
            })
            .await;
    }

    /// Record a durable attention delivery back to a requester's `open_work` item
    /// when a peer handoff starts, answers, is declined, or expires.
    pub(crate) async fn record_peer_handoff_wake(&self, requester: &str, work_id: &str, peer_person: &str, ref_id: &str, cause: &str) {
        self.record_peer_handoff_wake_with_branch(requester, work_id, None, peer_person, ref_id, cause).await;
    }

    pub(crate) async fn record_peer_handoff_wake_with_branch(&self, requester: &str, work_id: &str, branch_id: Option<&str>, peer_person: &str, ref_id: &str, cause: &str) {
        let belongs = self.read(|s| s.open_work.get(work_id).is_some_and(|i| i.person == requester && i.status.open()));
        if !belongs {
            return;
        }
        if matches!(cause, "peer_answered" | "peer_declined" | "peer_held" | "peer_expired") {
            if let Some(bid) = branch_id {
                self.set_peer_branch_waiting(requester, work_id, bid, ref_id, false).await;
            }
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
        self.due_notify.notify_one();
    }

    /// Expire open `peer_ask` cards whose `deadline` has passed, waking any linked
    /// requester `open_work` objective with `"peer_expired"` so it is never stranded.
    pub(crate) async fn expire_due_peer_handoffs(&self, now: chrono::DateTime<Utc>) {
        let expired: Vec<_> = self.read(|s| {
            s.inbox
                .items()
                .values()
                .filter(|i| i.kind == PEER_ASK_ITEM && i.resolution.is_none())
                .filter_map(|i| {
                    let dl_str = i.details["deadline"].as_str()?;
                    let dl = chrono::DateTime::parse_from_rfc3339(dl_str).ok()?.with_timezone(&Utc);
                    if dl > now {
                        return None;
                    }
                    Some((
                        i.id.clone(),
                        i.person.clone(),
                        i.details["asked_by"].as_str().filter(|x| !x.is_empty()).map(String::from),
                        i.details["work_id"].as_str().filter(|x| !x.is_empty()).map(String::from),
                        i.details["branch_id"].as_str().filter(|x| !x.is_empty()).map(String::from),
                    ))
                })
                .collect()
        });
        for (item_id, target_person, asked_by, work_id, branch_id) in expired {
            let iid = item_id.clone();
            let outcome = self
                .try_emit_all::<bool, ()>(move |s| {
                    if s.inbox.items().get(&iid).is_none_or(|i| i.resolution.is_some()) {
                        return crate::kernel::CheckedPlan::Replay(false);
                    }
                    let ev = Ev::ItemResolved { id: iid.clone(), decision: "expired".into(), scope: None, text: Some("peer request deadline elapsed".into()) };
                    crate::kernel::CheckedPlan::Emit(vec![("kernel".into(), ev)], true)
                })
                .await;
            if matches!(outcome, Ok(crate::commit::WriteOutcome::Committed { receipt: true, .. })) {
                if let (Some(req), Some(wid)) = (asked_by.as_deref(), work_id.as_deref()) {
                    self.record_peer_handoff_wake_with_branch(req, wid, branch_id.as_deref(), &target_person, &item_id, "peer_expired").await;
                }
            }
        }
    }
}

/// Earliest `deadline` among unresolved `peer_ask` items, for `next_sweep_wait`.
pub(crate) fn next_peer_ask_deadline(s: &crate::state::State) -> Option<chrono::DateTime<Utc>> {
    s.inbox
        .items()
        .values()
        .filter(|i| i.kind == PEER_ASK_ITEM && i.resolution.is_none())
        .filter_map(|i| chrono::DateTime::parse_from_rfc3339(i.details["deadline"].as_str()?).ok().map(|d| d.with_timezone(&Utc)))
        .min()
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
