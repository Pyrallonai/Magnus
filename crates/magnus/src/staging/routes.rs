//! HTTP routes and resolution entrypoints for staged drafts and actions,
//! including in-app Edit & Send (for both direct-input tools and provider-held
//! `NativeDraft` items) and feeding recurring edits into `edits_teach`.

use super::send::{self, Sent};
use super::{offered_scopes, Change, DestinationProvenance, GrantScope, Resolution, StageKind, StagedItem};
use crate::boundary::Action;
use crate::envelope::Destination;
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Snapshot of a staged message's effective recipient and content fields
/// (`shown.recipients` + `shown.content` overlaid with `input`).
pub(super) fn effective_fields(item: &StagedItem) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(shown) = &item.shown {
        if let Some(rec) = shown.get("recipients").and_then(Value::as_object) {
            for (k, v) in rec {
                out.insert(k.clone(), v.clone());
            }
        }
        if let Some(cnt) = shown.get("content").and_then(Value::as_object) {
            for (k, v) in cnt {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(inp) = item.input.as_object() {
        for (k, v) in inp {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub(super) fn addr_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
        Some(Value::String(s)) => s.split([',', ';']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(),
        _ => Vec::new(),
    }
}

/// Outcome of resolving a staged item, distinguishing accepted receipts from
/// state/validation conflicts (`409 Conflict` at the HTTP boundary).
pub(crate) enum ResolveOutcome {
    Ok(Value),
    Conflict(Value),
}

impl ResolveOutcome {
    fn into_value(self) -> Value {
        match self {
            ResolveOutcome::Ok(v) | ResolveOutcome::Conflict(v) => v,
        }
    }
}

impl Kernel {
    /// Resolve a staged item (sent, discarded, edited, or reconciled after
    /// external Gmail/Outlook draft send/delete). Sent performs the staged
    /// action through the gate (`send::send_staged_authorized`), once.
    pub async fn resolve_staged(self: &Arc<Self>, id: &str, outcome: Resolution, by: &str, scope: Option<GrantScope>) -> Result<Value> {
        self.resolve_staged_with_edit(id, outcome, by, scope, None).await
    }

    /// Resolve a staged item, optionally applying user-edited fields before sending through the gate.
    pub async fn resolve_staged_with_edit(self: &Arc<Self>, id: &str, outcome: Resolution, by: &str, scope: Option<GrantScope>, edited_input: Option<Value>) -> Result<Value> {
        Ok(self.resolve_staged_checked(id, outcome, by, scope, edited_input).await?.into_value())
    }

    /// Checked variant of `resolve_staged_with_edit` that distinguishes
    /// conflicting/ambiguous resubmissions (`ResolveOutcome::Conflict`) from
    /// accepted receipts (`ResolveOutcome::Ok`).
    pub(crate) async fn resolve_staged_checked(
        self: &Arc<Self>,
        id: &str,
        outcome: Resolution,
        by: &str,
        scope: Option<GrantScope>,
        edited_input: Option<Value>,
    ) -> Result<ResolveOutcome> {
        self.resolve_staged_checked_with_grace(id, outcome, by, scope, edited_input, None, None).await
    }

    /// Same as [`Self::resolve_staged_checked`] with an optional `grace_window_secs`
    /// undo window and explicit `graduated_destination` attached when creating a standing allow rule.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resolve_staged_checked_with_grace(
        self: &Arc<Self>,
        id: &str,
        outcome: Resolution,
        by: &str,
        scope: Option<GrantScope>,
        edited_input: Option<Value>,
        grace_window_secs: Option<u64>,
        graduated_destination: Option<String>,
    ) -> Result<ResolveOutcome> {
        let Some(_one) = send::Claim::take(id) else {
            return Ok(ResolveOutcome::Conflict(json!({ "id": id, "outcome": Value::Null, "sent": false, "executed": false, "why": "it is being resolved already" })));
        };
        let mut item = self.read(|s| s.staged.get(id).cloned()).ok_or_else(|| anyhow::anyhow!("unknown staged item {id}"))?;
        if let Some(done) = item.resolution {
            return Ok(ResolveOutcome::Conflict(json!({ "id": id, "outcome": done, "sent": false, "executed": false, "why": "it was resolved already" })));
        }
        // Resolve the planned branch before any native draft edit or
        // immediate-send fallback (§1.3): an already-approved plan must never
        // mutate a draft or fall through into `send_staged_authorized`.
        if let Some(plan) = item.plan.clone() {
            return Box::pin(self.resolve_planned_item(item, plan, outcome, by, scope, edited_input)).await;
        }
        if item.reservation.as_ref().is_some_and(|r| r.unconditional && r.dispatch_at.is_some() && !r.cancelled) {
            return Ok(ResolveOutcome::Conflict(json!({
                "id": id,
                "outcome": Value::Null,
                "sent": false,
                "executed": false,
                "grace_active": true,
                "why": "staged item is in an active undo grace window; use POST /v1/staged/{id}/grace",
            })));
        }
        let should_send = matches!(outcome, Resolution::Sent | Resolution::Edited);
        if should_send && self.read(|s| s.staged.is_legacy_unplanned(id)) {
            return Ok(ResolveOutcome::Conflict(json!({
                "id": id,
                "outcome": Value::Null,
                "sent": false,
                "executed": false,
                "legacy_unplanned": true,
                "why": "legacy unplanned send is quarantined until discarded or restaged",
            })));
        }
        if let Some(Value::Object(patch)) = edited_input.filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
            let before_map = effective_fields(&item);
            let mut after_map = before_map.clone();
            for (k, v) in &patch {
                after_map.insert(k.clone(), v.clone());
            }
            let before_val = Value::Object(before_map);
            let after_val = Value::Object(after_map.clone());
            if by == format!("person:{}", item.person) {
                self.observe_edit(&item.person, &item.run, &item.id, &item.sentence, &before_val, &after_val).await;
            }
            let update_tool = format!("{}__update_draft", item.app);
            let native_draft = match &item.kind {
                StageKind::NativeDraft { draft_id: Some(d) } if should_send && crate::boundary::facts(self, &update_tool).is_some() => Some(d.clone()),
                _ => None,
            };
            if let Some(draft_id) = native_draft {
                let update_args = json!({
                    "draft_id": draft_id,
                    "to": addr_list(after_map.get("to")),
                    "cc": addr_list(after_map.get("cc")),
                    "bcc": addr_list(after_map.get("bcc")),
                    "subject": after_map.get("subject").and_then(Value::as_str).unwrap_or_default(),
                    "body": after_map.get("body").and_then(Value::as_str).unwrap_or_default(),
                });
                if let Err(why) = self.update_staged_draft(&mut item, &update_args, by).await? {
                    return Ok(ResolveOutcome::Ok(json!({ "id": id, "outcome": Value::Null, "sent": false, "executed": false, "why": why })));
                }
            } else {
                if let Some(base) = item.input.as_object_mut() {
                    for (k, v) in patch {
                        base.insert(k, v);
                    }
                } else {
                    item.input = Value::Object(patch);
                }
                for addr in crate::tools::addresses_in(&item.input.to_string()) {
                    if !item.provenance.iter().any(|p| p.destination.eq_ignore_ascii_case(&addr)) {
                        item.provenance.push(DestinationProvenance { destination: addr, source: "Edited by you before sending".into() });
                    }
                }
                if outcome == Resolution::Edited {
                    let a = Action {
                        run: item.run.clone(),
                        call_id: item.id.clone(),
                        step_id: item.id.clone(),
                        tool: item.tool.clone(),
                        input: item.input.clone(),
                        issuer: crate::boundary::Issuer::Model,
                    };
                    item.hash = Some(crate::boundary::shown_hash(&a, None));
                }
            }
        }
        let mut grant_id = None;
        if should_send {
            match self.send_staged_authorized(&item, by, super::StagedAuth::OrdinaryApproved).await? {
                Sent::Done => {}
                Sent::Changed(again) => {
                    self.emit("kernel", Ev::Staged(Change::Resolved { id: id.to_string(), outcome: Resolution::Edited, by: by.to_string(), grant_id: None })).await?;
                    return Ok(ResolveOutcome::Ok(
                        json!({ "id": id, "outcome": Resolution::Edited, "sent": false, "executed": false, "staged_again": again, "why": "where it goes changed since it was staged" }),
                    ));
                }
                Sent::NotDone(why) => return Ok(ResolveOutcome::Ok(json!({ "id": id, "outcome": Value::Null, "sent": false, "executed": false, "why": why }))),
            }
            if let Some(sc) = scope.filter(|s| *s != GrantScope::Once) {
                let valid_item_targets = super::streaks::item_targets(&item);
                let target_dests: Vec<String> = if let Some(explicit) = graduated_destination.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    valid_item_targets.iter().find(|(_, t)| t.eq_ignore_ascii_case(explicit)).map(|(_, t)| vec![t.clone()]).unwrap_or_default()
                } else {
                    let mut raw: Vec<String> = item
                        .provenance
                        .iter()
                        .filter_map(|p| {
                            let parsed = Destination::parse_for_app(&item.app, &p.destination)?;
                            match sc {
                                GrantScope::Recipient => Some(parsed.display()),
                                GrantScope::Domain => match parsed {
                                    Destination::Email { domain, .. } => Some(format!("@{domain}")),
                                    _ => None,
                                },
                                GrantScope::Once => None,
                            }
                        })
                        .collect();
                    raw.sort();
                    raw.dedup();
                    if grace_window_secs.is_some() {
                        self.read(|s| {
                            raw.into_iter()
                                .filter(|t| {
                                    let norm = if t.starts_with('@') { t.to_ascii_lowercase() } else { crate::rules::normalized(t) };
                                    s.staged.streaks.streak(&item.person, &item.app, &item.tool, &norm) >= super::streaks::TRUST_STREAK_THRESHOLD
                                })
                                .collect()
                        })
                    } else {
                        raw
                    }
                };
                if !target_dests.is_empty() {
                    if let Ok(mut compiled) = crate::asks::always_rule(&item.person, &item.app, &item.tool, &target_dests) {
                        if let Some(secs) = grace_window_secs.filter(|s| *s > 0 && *s <= crate::rules::MAX_GRACE_WINDOW_SECS) {
                            compiled.grace_window_secs = Some(secs);
                            compiled.tier = Some(2);
                        }
                        let rid = new_id("rule");
                        self.emit(
                            by,
                            Ev::Rule(crate::rules::Change::Proposed {
                                id: rid.clone(),
                                person: item.person.clone(),
                                words: Some(format!("Allow {} to {}", item.tool, target_dests.join(", "))),
                                compiled: Some(compiled),
                            }),
                        )
                        .await?;
                        self.emit(by, Ev::Rule(crate::rules::Change::Accepted { id: rid.clone() })).await?;
                        grant_id = Some(rid);
                    }
                }
            }
        }
        self.emit("kernel", Ev::Staged(Change::Resolved { id: id.to_string(), outcome, by: by.to_string(), grant_id: grant_id.clone() })).await?;
        Ok(ResolveOutcome::Ok(json!({ "id": id, "outcome": outcome, "grant_id": grant_id, "sent": should_send, "executed": should_send })))
    }

    /// Guarded resolution path for planned staged items (`item.plan.is_some()`).
    /// Runs before any native draft edit or immediate-send fallback:
    /// - Initial unedited `Sent` approves the plan once.
    /// - Repeated identical `Sent` replays the approval receipt without sending.
    /// - Conflicting or ambiguous edits (including edits on an already-approved
    ///   plan) return `ResolveOutcome::Conflict` before any draft mutation.
    /// - A genuine edit on an unapproved plan invalidates the old revision and
    ///   restages a fresh unapproved planned item atomically.
    async fn resolve_planned_item(
        self: &Arc<Self>,
        item: StagedItem,
        plan: super::Plan,
        outcome: Resolution,
        by: &str,
        scope: Option<GrantScope>,
        edited_input: Option<Value>,
    ) -> Result<ResolveOutcome> {
        let id = item.id.clone();
        let conflict =
            |why: &str| ResolveOutcome::Conflict(json!({ "id": id, "outcome": Value::Null, "approved": plan.approved_by.is_some(), "sent": false, "executed": false, "why": why }));
        let patch = match edited_input {
            Some(Value::Object(map)) if !map.is_empty() => Some(map),
            Some(Value::Object(_)) | Some(Value::Null) | None => None,
            Some(_) => return Ok(conflict("edited_input must be an object")),
        };
        match outcome {
            Resolution::Discarded | Resolution::SentExternally | Resolution::DeletedExternally | Resolution::Replied => {
                if patch.is_some() {
                    return Ok(conflict("cannot submit edits with that resolution"));
                }
                let id_owned = id.clone();
                let by_owned = by.to_string();
                let receipt = json!({ "id": id, "outcome": outcome, "grant_id": Value::Null, "sent": false, "executed": false });
                let written = self
                    .try_emit_all(|s| {
                        let Some(cur) = s.staged.get(&id_owned) else {
                            return crate::kernel::CheckedPlan::Conflict("unknown staged item".to_string());
                        };
                        if cur.resolution.is_some() {
                            return crate::kernel::CheckedPlan::Conflict("staged item already resolved".to_string());
                        }
                        crate::kernel::CheckedPlan::Emit(
                            vec![("kernel".into(), Ev::Staged(Change::Resolved { id: id_owned.clone(), outcome, by: by_owned.clone(), grant_id: None }))],
                            receipt.clone(),
                        )
                    })
                    .await?;
                Ok(match written {
                    crate::commit::WriteOutcome::Committed { receipt, .. } | crate::commit::WriteOutcome::Replayed(receipt) => ResolveOutcome::Ok(receipt),
                    crate::commit::WriteOutcome::Conflict(why) => conflict(&why),
                })
            }
            Resolution::Sent if patch.is_none() => {
                if by != format!("person:{}", item.person) {
                    return Ok(conflict("only the person a staged item is for approves it"));
                }
                if scope.is_some_and(|s| s != GrantScope::Once) {
                    return Ok(conflict("planned approval does not issue a standing grant"));
                }
                match self.approve_plan_checked(&id, by).await? {
                    crate::commit::WriteOutcome::Committed { receipt, .. } | crate::commit::WriteOutcome::Replayed(receipt) => Ok(ResolveOutcome::Ok(receipt)),
                    crate::commit::WriteOutcome::Conflict(why) => Ok(conflict(&why)),
                }
            }
            Resolution::Edited | Resolution::Sent => {
                if by != format!("person:{}", item.person) {
                    return Ok(conflict("only the person a staged item is for edits it"));
                }
                if scope.is_some_and(|s| s != GrantScope::Once) {
                    return Ok(conflict("planned edit does not issue a standing grant"));
                }
                let Some(patch) = patch else {
                    return Ok(conflict("edited_input is required to edit a planned send"));
                };
                if plan.approved_by.is_some() {
                    return Ok(conflict("approved plan cannot be edited in place; cancel and restage instead"));
                }
                let before_map = effective_fields(&item);
                let mut after_map = before_map.clone();
                for (k, v) in &patch {
                    after_map.insert(k.clone(), v.clone());
                }
                let before_val = Value::Object(before_map);
                let after_val = Value::Object(after_map.clone());
                self.observe_edit(&item.person, &item.run, &item.id, &item.sentence, &before_val, &after_val).await;

                let mut next = item.clone();
                next.resolution = None;
                next.grant_id = None;
                next.plan = Some(super::Plan { approved_by: None, hold: None, ..plan.clone() });

                let update_tool = format!("{}__update_draft", next.app);
                let native_draft = match &next.kind {
                    StageKind::NativeDraft { draft_id: Some(d) } if crate::boundary::facts(self, &update_tool).is_some() => Some(d.clone()),
                    _ => None,
                };
                if let Some(draft_id) = native_draft {
                    let update_args = json!({
                        "draft_id": draft_id,
                        "to": addr_list(after_map.get("to")),
                        "cc": addr_list(after_map.get("cc")),
                        "bcc": addr_list(after_map.get("bcc")),
                        "subject": after_map.get("subject").and_then(Value::as_str).unwrap_or_default(),
                        "body": after_map.get("body").and_then(Value::as_str).unwrap_or_default(),
                    });
                    if let Err(why) = self.update_staged_draft(&mut next, &update_args, by).await? {
                        return Ok(ResolveOutcome::Conflict(json!({ "id": id, "outcome": Value::Null, "approved": false, "sent": false, "executed": false, "why": why })));
                    }
                    next.id = new_id("staged");
                    next.created_at = chrono::Utc::now();
                } else {
                    next.id = new_id("staged");
                    next.created_at = chrono::Utc::now();
                    if let Some(base) = next.input.as_object_mut() {
                        for (k, v) in patch {
                            base.insert(k, v);
                        }
                    } else {
                        next.input = Value::Object(patch);
                    }
                    for addr in crate::tools::addresses_in(&next.input.to_string()) {
                        if !next.provenance.iter().any(|p| p.destination.eq_ignore_ascii_case(&addr)) {
                            next.provenance.push(DestinationProvenance { destination: addr, source: "Edited by you before sending".into() });
                        }
                    }
                    let a = Action {
                        run: next.run.clone(),
                        call_id: next.id.clone(),
                        step_id: next.id.clone(),
                        tool: next.tool.clone(),
                        input: next.input.clone(),
                        issuer: crate::boundary::Issuer::Model,
                    };
                    next.hash = Some(crate::boundary::shown_hash(&a, None));
                }

                let next_id = next.id.clone();
                let id_owned = id.clone();
                let by_owned = by.to_string();
                let receipt = json!({
                    "id": id,
                    "outcome": Resolution::Edited,
                    "approved": false,
                    "sent": false,
                    "executed": false,
                    "staged_again": next_id,
                    "why": "edited plan requires approval of the new revision",
                });
                let written = self
                    .try_emit_all(|s| {
                        let still_unapproved = s.staged.get(&id_owned).is_some_and(|cur| cur.resolution.is_none() && cur.plan.as_ref().is_some_and(|p| p.approved_by.is_none()));
                        if !still_unapproved {
                            return crate::kernel::CheckedPlan::Conflict("planned send changed before edit could be restaged".to_string());
                        }
                        crate::kernel::CheckedPlan::Emit(
                            vec![
                                ("kernel".into(), Ev::Staged(Change::Resolved { id: id_owned.clone(), outcome: Resolution::Edited, by: by_owned.clone(), grant_id: None })),
                                ("kernel".into(), Ev::Staged(Change::Created(Box::new(next.clone())))),
                            ],
                            receipt.clone(),
                        )
                    })
                    .await?;
                Ok(match written {
                    crate::commit::WriteOutcome::Committed { receipt, .. } | crate::commit::WriteOutcome::Replayed(receipt) => ResolveOutcome::Ok(receipt),
                    crate::commit::WriteOutcome::Conflict(why) => conflict(&why),
                })
            }
        }
    }
}

#[derive(Deserialize)]
pub struct ResolveBody {
    pub outcome: Resolution,
    #[serde(default)]
    pub scope: Option<GrantScope>,
    #[serde(default)]
    pub edited_input: Option<Value>,
    #[serde(default)]
    pub grace_window_secs: Option<u64>,
    #[serde(default)]
    pub graduated_destination: Option<String>,
}

/// `GET /v1/staged`: open staged drafts/actions for the signed-in person,
/// rendered from server read-back with destination provenance and offered scope steps.
pub async fn list_route(
    axum::extract::State(k): axum::extract::State<Arc<Kernel>>,
    crate::extract::Caller(p): crate::extract::Caller,
    h: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let etag = crate::api::seq_etag(&k, &p.id);
    if let Some(r) = crate::api::not_modified(&h, &etag) {
        return r;
    }
    let items: Vec<Value> = k.read(|s| {
        s.staged
            .open_for(&p.id)
            .into_iter()
            .map(|item| {
                let dests: Vec<Destination> = item.provenance.iter().filter_map(|pr| Destination::parse_for_app(&item.app, &pr.destination)).collect();
                json!({
                    "id": item.id,
                    "run": item.run,
                    "task": item.task,
                    "tool": item.tool,
                    "app": item.app,
                    "app_title": item.app_title,
                    "account": item.account,
                    "kind": item.kind,
                    "sentence": item.sentence,
                    "input": item.input,
                    "shown": item.shown,
                    "provenance": item.provenance,
                    "offered_scopes": offered_scopes(&dests),
                    "created_at": item.created_at,
                    "plan": item.plan,
                    "condition": super::condition_routes::condition_view(s, item),
                    "grace": super::grace::grace_view(s, item),
                    "graduation_hint": super::streaks::graduation_hint_for(s, item),
                    "legacy_unplanned": s.staged.is_legacy_unplanned(&item.id),
                })
            })
            .collect()
    });
    crate::api::with_etag(axum::Json(json!({ "items": items })).into_response(), &etag)
}

/// `POST /v1/staged/{id}`: send, discard, edit, or reconcile a staged item
/// belonging to the signed-in person, optionally recording a sticky scope grant.
pub async fn resolve_route(
    axum::extract::State(k): axum::extract::State<Arc<Kernel>>,
    crate::extract::Caller(p): crate::extract::Caller,
    axum::extract::Path(id): axum::extract::Path<String>,
    crate::extract::Body(body): crate::extract::Body<ResolveBody>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    let owner = k.read(|s| s.staged.get(&id).map(|i| (i.person.clone(), i.resolution.is_some())));
    match owner {
        None => return (StatusCode::NOT_FOUND, axum::Json(json!({ "error": "no such staged item" }))).into_response(),
        Some((who, _)) if who != p.id => return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "not your staged item" }))).into_response(),
        Some((_, true)) => return (StatusCode::CONFLICT, axum::Json(json!({ "error": "staged item already resolved" }))).into_response(),
        Some((_, false)) => {}
    }
    match k
        .resolve_staged_checked_with_grace(&id, body.outcome, &format!("person:{}", p.id), body.scope, body.edited_input, body.grace_window_secs, body.graduated_destination)
        .await
    {
        Ok(ResolveOutcome::Ok(v)) => axum::Json(v).into_response(),
        Ok(ResolveOutcome::Conflict(v)) => (StatusCode::CONFLICT, axum::Json(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "error": e.to_string() }))).into_response(),
    }
}
