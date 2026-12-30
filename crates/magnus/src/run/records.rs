//! Run records (contract, plan, completion, failure, questions, proposals,
//! waits, observations and interrupts) that the loop writes to the log
//! itself (K21). Run records grant nothing.

use super::{admission, Flow};
use crate::events::Ev;
use crate::kernel::{new_id, Kernel};
use crate::state::Run;
use crate::tools::Label;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;

impl Kernel {
    pub(crate) async fn result(&self, run: &str, call_id: &str, text: impl Into<String>, is_error: bool) -> Result<()> {
        self.result_with(run, call_id, text, is_error, None).await
    }

    /// A record's result, with what the app draws from it (`data`).
    pub(crate) async fn result_with(&self, run: &str, call_id: &str, text: impl Into<String>, is_error: bool, data: Option<Value>) -> Result<()> {
        self.result_labelled(run, call_id, text, is_error, data, (Label::PRINCIPAL, vec![])).await
    }

    /// A result whose text carries `taint` (a label and its private
    /// sources), as the content it shows came in
    /// (an artifact a tainted run wrote): the run reading it takes it on.
    pub(crate) async fn result_labelled(&self, run: &str, call_id: &str, text: impl Into<String>, is_error: bool, data: Option<Value>, taint: (Label, Vec<String>)) -> Result<()> {
        let (label, sources) = taint;
        self.emit(
            "kernel",
            Ev::ToolResult {
                run: run.into(),
                call_id: call_id.into(),
                key: None,
                status: if is_error { "failed".into() } else { "done".into() },
                text: text.into(),
                is_error,
                label,
                data,
                sources,
                check: false,
            },
        )
        .await?;
        Ok(())
    }

    /// An inbox item for a run record. Its id comes from the call, so a crash
    /// between the item and the call's result does not make a second one.
    /// An inbox item for the run, unless it is already there: its id, and the event to write when it is new.
    fn item_event(&self, run: &Run, kind: &str, summary: String, mut details: Value) -> (String, Option<Ev>) {
        use sha2::Digest;
        let call = details["call_id"].as_str().unwrap_or_default().to_string();
        let id = if call.is_empty() { new_id("item") } else { format!("item_{}", &hex::encode(sha2::Sha256::digest(format!("{}\n{call}\n{kind}", run.id).as_bytes()))[..32]) };
        if self.read(|s| s.inbox.items().contains_key(&id)) {
            return (id, None);
        }
        details["taint"] = json!({ "untrusted": run.untrusted, "private": run.private });
        let ev = Ev::Item { id: id.clone(), item_kind: kind.into(), task: Some(run.task.clone()), run: Some(run.id.clone()), person: run.person.clone(), summary, details };
        (id, Some(ev))
    }

    pub(crate) async fn item(&self, run: &Run, kind: &str, summary: String, details: Value) -> Result<String> {
        let (id, ev) = self.item_event(run, kind, summary, details);
        if let Some(ev) = ev {
            self.emit("kernel", ev).await?;
        }
        Ok(id)
    }

    pub(crate) async fn record_call(self: &Arc<Self>, run: &Run, call_id: &str, _step_id: &str, name: &str, input: &Value) -> Result<Flow> {
        let rid = run.id.as_str();
        // The one rule of what a run may use (`admission`): a chat turn has
        // no contract, plan or Done, and ends with its answer.
        match self.admits(run, name) {
            Ok(()) => {}
            Err(admission::Refusal::Halted { reason, .. }) => {
                self.suspend(rid, &reason, None).await?;
                return Ok(Flow::Stop);
            }
            Err(admission::Refusal::Denied { why, .. }) => {
                self.result(rid, call_id, why, true).await?;
                return Ok(Flow::Continue);
            }
        }
        if name == "show" {
            return self.show(run, call_id, input).await;
        }
        if let Some(flow) = self.ui_record(run, call_id, name, input).await {
            return flow;
        }
        if let Some(flow) = self.artifact_record(run, call_id, name, input).await {
            return flow;
        }
        match name {
            "task_plan" => match validate_plan(input) {
                Ok(()) => {
                    let version = run.plan_version + 1;
                    self.emit("model", Ev::Plan { run: rid.into(), version, plan: input.clone() }).await?;
                    self.result(rid, call_id, format!("Progress recorded (version {version}); it is shown on the task's card."), false).await?;
                }
                Err(why) => self.result(rid, call_id, format!("The plan was not recorded: {why}. A retry with the same plan will not help."), true).await?,
            },
            "task_complete" => return self.complete(run, call_id, input).await,
            "task_fail" => {
                let reason = input["reason"].as_str().unwrap_or("no reason given").to_string();
                let disp = crate::run::disposition::Disposition::AttemptFailed { reason, by: "model".into(), stop_raw: None };
                return self.commit_disposition(run, disp, Some(call_id)).await;
            }
            "ask_principal" => {
                let q = input["question"].as_str().unwrap_or_default().to_string();
                let op_id = input["operation_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let work_id = input["work_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                let has_sibling_calls = run.pending_calls().iter().any(|(_, c)| c.id != call_id);
                let (item, ev) = self.item_event(
                    run,
                    "question",
                    q.clone(),
                    json!({
                        "call_id": call_id,
                        "question": q,
                        "options": input["options"],
                        "operation_id": op_id,
                        "work_id": work_id,
                        "non_blocking": has_sibling_calls,
                    }),
                );
                if let Some(ref wid) = work_id {
                    let _ = self
                        .bind_work_blocker(crate::open_work::WorkBlockerSpec {
                            person: &run.person,
                            run_id: rid,
                            work_id: wid,
                            request_id: &item,
                            operation_id: op_id.clone(),
                            kind: "question",
                            summary: &q,
                            blocks_all_branches: !has_sibling_calls,
                        })
                        .await;
                } else {
                    self.bind_work_blockers_for_run(&run.person, rid, &item, op_id.clone(), "question", &q, !has_sibling_calls).await;
                }
                if has_sibling_calls {
                    // Sibling independent calls exist in this reply: record the question card
                    // without suspending the whole run so unrelated branches continue.
                    if let Some(ev) = ev {
                        self.emit("kernel", ev).await?;
                    }
                    let receipt = json!({
                        "request_id": item,
                        "operation_id": op_id,
                        "work_id": work_id,
                        "status": "waiting_for_principal",
                    });
                    self.emit(
                        "kernel",
                        Ev::ToolResult {
                            run: rid.into(),
                            call_id: call_id.into(),
                            key: None,
                            status: "waiting_for_principal".into(),
                            text: format!("Question {item} sent to the person for the blocked operation; remaining calls proceed."),
                            is_error: false,
                            label: crate::tools::Label::PRINCIPAL,
                            data: Some(receipt),
                            sources: vec![],
                            check: false,
                        },
                    )
                    .await?;
                    return Ok(Flow::Continue);
                }
                self.suspend_on(rid, "question", item, ev).await?;
                return Ok(Flow::Stop);
            }
            "propose_policy" => {
                let layer = input["layer"].as_str().unwrap_or_default().to_string();
                let cedar = input["cedar"].as_str().unwrap_or_default().to_string();
                let layer_ok = crate::policy::layers::Layer::parse(&layer).is_some_and(|l| l.proposable_by(&run.person));
                match (layer_ok, crate::policy::validate(&cedar)) {
                    (true, Ok(())) => {
                        if let Err(why) = crate::policy::layers::tightens_only(&layer, &cedar) {
                            self.result(rid, call_id, format!("{why} A retry with the same text will not help."), true).await?;
                        } else if let Some(denied) = self.loop_deny(run, "suggest", None) {
                            self.result(rid, call_id, format!("{denied}. A retry will not help."), true).await?;
                        } else {
                            let item = self
                                .item(
                                    run,
                                    "policy_proposal",
                                    format!("The agent proposes a policy change for {layer}."),
                                    json!({ "layer": layer, "cedar": cedar, "rationale": input["rationale"], "call_id": call_id }),
                                )
                                .await?;
                            self.result(rid, call_id, format!("Proposal {item} sent to whoever owns the {layer} policy. It changes nothing until they accept it."), false).await?;
                        }
                    }
                    (false, _) => {
                        self.result(rid, call_id, format!("Unknown layer: use org, group/<id> or user/{}. A retry with the same layer will not help.", run.person), true).await?
                    }
                    (_, Err(e)) => self.result(rid, call_id, format!("The policy does not parse: {e}. A retry with the same text will not help."), true).await?,
                }
            }
            "end_schedule" => match self.read(|s| s.task_schedule(&run.task)) {
                Some((id, sc)) => {
                    let reason = input["reason"].as_str().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("its run ended it").to_string();
                    let title = self.schedule_title(&sc).await?;
                    let notice = self.notice_to(
                        Some(run.task.clone()),
                        Some(rid.to_string()),
                        sc.person.clone(),
                        format!("A schedule ended itself: {title}"),
                        json!({ "reason": "schedule_ended", "evidence": { "schedule": id, "why": reason } }),
                    );
                    self.emit_all(vec![("model", Ev::ScheduleEnded(crate::events::ScheduleEndedPayload { id, reason, run: Some(rid.to_string()) })), ("kernel", notice)]).await?;
                    self.result(rid, call_id, "The schedule has ended; no more runs will start. This run goes on.", false).await?;
                }
                None => self.result(rid, call_id, "This task was not started by a schedule that is still set. A retry will not help.", true).await?,
            },
            "wait_until" => {
                let at = input["at"].as_str().unwrap_or_default();
                match chrono::DateTime::parse_from_rfc3339(at) {
                    Ok(t) => {
                        let until = t.with_timezone(&chrono::Utc);
                        self.result(rid, call_id, format!("Waiting until {}.", until.to_rfc3339()), false).await?;
                        self.emit("model", Ev::Wait { run: rid.into(), until }).await?;
                        self.suspend(rid, "timer", None).await?;
                        return Ok(Flow::Stop);
                    }
                    Err(e) => self.result(rid, call_id, format!("Not an RFC 3339 time ({e}). A retry with the same value will not help."), true).await?,
                }
            }
            "notify" => {
                let m = input["message"].as_str().unwrap_or_default().to_string();
                self.item(run, "message", m, json!({ "from": "agent", "call_id": call_id })).await?;
                self.result(rid, call_id, "Sent.", false).await?;
            }
            "observe" => {
                let (what, why, evidence) =
                    (input["what"].as_str().unwrap_or_default().trim(), input["why"].as_str().unwrap_or_default().trim(), input["evidence"].as_str().unwrap_or_default().trim());
                if what.is_empty() || why.is_empty() || evidence.is_empty() {
                    self.result(rid, call_id, "observe needs what, why and evidence. A retry with the same values will not help.", true).await?;
                } else if let Some(denied) = self.loop_deny(run, "suggest", None) {
                    self.result(rid, call_id, format!("{denied}. A retry will not help."), true).await?;
                } else {
                    let at = self.notify_due(&run.person);
                    let item =
                        self.item(run, "observation", what.to_string(), json!({ "why": why, "evidence": evidence, "call_id": call_id, "notify_at": at.to_rfc3339() })).await?;
                    self.result(rid, call_id, format!("Queued as observation {item} for the person's next session."), false).await?;
                }
            }
            "interrupt" => {
                let (what, why) = (input["what"].as_str().unwrap_or_default().trim(), input["why"].as_str().unwrap_or_default().trim());
                if what.is_empty() || why.is_empty() {
                    self.result(rid, call_id, "interrupt needs what and why. A retry with the same values will not help.", true).await?;
                } else {
                    let (said, err) = self.interrupt_for(run, what, why, call_id).await?;
                    self.result(rid, call_id, said, err).await?;
                }
            }
            _ => self.result(rid, call_id, format!("{name} is not a run record."), true).await?,
        }
        Ok(Flow::Continue)
    }

    /// A chat turn shows components below its answer (U8). Their shape is
    /// checked like a deliverable's; a reply of answer text and `show` calls
    /// only is the turn's last, so the text streams first and the components
    /// are drawn after it.
    async fn show(self: &Arc<Self>, run: &Run, call_id: &str, input: &Value) -> Result<Flow> {
        let rid = run.id.as_str();
        if !self.run_kind(rid).is_chat_turn() {
            self.result(rid, call_id, "show is for chat. A task's outcome is the deliverable of task_complete.", true).await?;
            return Ok(Flow::Continue);
        }
        if let Err(why) = crate::compose::validate_shown(&input["components"]) {
            self.result(rid, call_id, format!("Nothing was shown: {why}. Fix it; a retry with the same components will not help."), true).await?;
            return Ok(Flow::Continue);
        }
        self.result(rid, call_id, "Shown below your answer.", false).await?;
        let Some(run) = self.read(|s| s.runs.get(rid).cloned()) else { return Ok(Flow::Stop) };
        let Some(last) = run.replies.last() else { return Ok(Flow::Continue) };
        let answer = last.text();
        if run.pending_calls().is_empty() && !answer.is_empty() && last.calls().iter().all(|c| c.tool() == Some("show")) {
            self.end_chat_turn(&run, answer).await?;
            return Ok(Flow::Stop);
        }
        Ok(Flow::Continue)
    }

    /// A chat turn ends with its answer and what it showed: no contract, no
    /// Done check. What it did on the way went through execute().
    pub(crate) async fn end_chat_turn(self: &Arc<Self>, run: &Run, answer: String) -> Result<()> {
        let _ = self.commit_disposition(run, crate::run::disposition::Disposition::TurnEnded { answer }, None).await?;
        Ok(())
    }

    /// The agent reports the work done (spec rev 147, Recovery §2). Nothing is
    /// put to a contract: the result carries what the record proves. The server
    /// attaches receipts and read-backs from the boundary log; sources and
    /// deliverable shape are verified, and a text-only deliverable succeeds
    /// without requiring external tool calls.
    async fn complete(self: &Arc<Self>, run: &Run, call_id: &str, input: &Value) -> Result<Flow> {
        let rid = run.id.as_str();
        let view = input.get("deliverable").cloned().unwrap_or(Value::Null);
        let spoken = input["spoken"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from);
        let files: Vec<String> = run.outputs.iter().map(|(_, n, ..)| n.clone()).collect();
        if let Err(why) = crate::compose::validate(&view, &files) {
            self.result(rid, call_id, format!("The deliverable was not accepted: {why}."), true).await?;
            return Ok(Flow::Continue);
        }
        if spoken.as_ref().is_some_and(|t| t.chars().count() > crate::compose::MAX_SPOKEN) {
            self.result(rid, call_id, format!("The spoken script is longer than {} characters.", crate::compose::MAX_SPOKEN), true).await?;
            return Ok(Flow::Continue);
        }
        let sources = match crate::evidence::cited(run, &input["sources"]) {
            Ok(s) => s,
            Err(why) => {
                self.result(rid, call_id, format!("The result was not accepted: {why}."), true).await?;
                return Ok(Flow::Continue);
            }
        };
        let summary = input["summary"].as_str().unwrap_or_default().to_string();
        let (read_back_mismatches, output_refs) = self.read(|s| {
            let mismatches: Vec<String> = s.evidence.read_backs(rid).iter().filter(|r| r.matches == Some(false)).map(|r| r.tool.clone()).collect();
            let mut refs = files;
            for art_id in s.artifacts.written_by_run(rid) {
                if !refs.contains(&art_id) {
                    refs.push(art_id);
                }
            }
            (mismatches, refs)
        });
        let env = crate::run::disposition::ResultEnvelope { deliverable: view, summary, spoken, sources, output_refs, read_back_mismatches };
        self.commit_disposition(run, crate::run::disposition::Disposition::Result(Box::new(env)), Some(call_id)).await
    }
}

/// Shape only, never content (K36). The agent's `task_plan` and the
/// person's edit on the task page (`api::task_plan`) both meet it.
pub(crate) fn validate_plan(p: &Value) -> std::result::Result<(), String> {
    let units = p["units"].as_array().filter(|u| !u.is_empty()).ok_or("it has no units")?;
    if units.len() > 50 {
        return Err("at most 50 units; group some".into());
    }
    let mut ids = std::collections::HashSet::new();
    for u in units {
        let id = u["id"].as_str().filter(|s| !s.is_empty()).ok_or("a unit has no id")?;
        if !ids.insert(id) {
            return Err(format!("unit id {id} is used twice"));
        }
        if u["goal"].as_str().map(str::trim).unwrap_or_default().is_empty() {
            return Err(format!("unit {id} has no goal"));
        }
        if let Some(st) = u.get("status").filter(|v| !v.is_null()) {
            if !["pending", "active", "done", "dropped"].contains(&st.as_str().unwrap_or_default()) {
                return Err(format!("unit {id}: status is one of pending, active, done, dropped"));
            }
        }
    }
    Ok(())
}
