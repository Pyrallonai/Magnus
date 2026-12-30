//! What every channel does with a press of Approve or Reject from a linked
//! account: it decides the ask as the app's buttons do. (A message is the
//! intake's: `channels::intake`.)

use super::{Binding, Change};
use crate::events::Ev;
use crate::kernel::Kernel;
use anyhow::Result;
use serde_json::json;
use std::sync::Arc;

/// Decide `item` as `b`'s person, through the app's own path, and record
/// that it was decided on `channel`. What the presser is told.
pub async fn decide(k: &Arc<Kernel>, channel: &str, b: &Binding, item: &str, decision: &str) -> Result<String> {
    decide_action(k, channel, b, item, decision, None).await
}

/// Execute a rich channel button or signed-link action (`approve`, `reject`,
/// `answer`, `always`, `decline`, `opt:<idx>`, `grace_cancel:<rev>`, `grace_send_now:<rev>`)
/// with idempotent `command_id` and `expected_revision` checks.
pub async fn decide_action(k: &Arc<Kernel>, channel: &str, b: &Binding, item: &str, action: &str, command_id: Option<String>) -> Result<String> {
    let Some(p) = k.person(&b.person) else { return Ok("This account is not linked to Magnus.".into()) };
    if let Some((grace_kind, rev_str)) = action.strip_prefix("grace_cancel:").map(|r| ("cancel", r)).or_else(|| action.strip_prefix("grace_send_now:").map(|r| ("send_now", r))) {
        let lookup = k.read(|s| {
            let it = s.inbox.items().get(item).filter(|i| i.person == p.id)?;
            let sid = it.details["staged_id"].as_str()?.to_string();
            let cur_rev = s.staged.get(&sid).map_or(0, |st| st.revision);
            Some((sid, cur_rev, it.resolution.is_some()))
        });
        let Some((staged_id, cur_rev, already_resolved)) = lookup else {
            return Ok("This scheduled send is no longer pending.".into());
        };
        let expected_revision = rev_str.parse::<u64>().ok().unwrap_or(cur_rev);
        let operation = if grace_kind == "cancel" { crate::staging::GraceOp::Cancel } else { crate::staging::GraceOp::SendNow };
        let cmd_id = command_id.unwrap_or_else(|| format!("chan:{channel}:{item}:{grace_kind}:{expected_revision}"));
        let body = crate::staging::GraceCommandBody { command_id: cmd_id, expected_revision, operation, edited_input: None };
        return match k.handle_grace_command(&staged_id, &p.id, body).await? {
            crate::staging::GraceCommandResult::Ok(_) => {
                if !already_resolved {
                    let dec = if grace_kind == "cancel" { "grace_cancelled" } else { "grace_sent" };
                    let actor = format!("person:{}", p.id);
                    let _ = k
                        .emit_all(vec![
                            (&actor as &str, Ev::ItemResolved { id: item.into(), decision: dec.into(), scope: None, text: None }),
                            (&actor, Ev::Channel(Change::Answered { person: p.id.clone(), channel: channel.into(), item: item.into(), decision: dec.into() })),
                        ])
                        .await;
                }
                Ok(if grace_kind == "cancel" { "Cancelled scheduled send." } else { "Sent now." }.into())
            }
            crate::staging::GraceCommandResult::Conflict(v) => Ok(v["error"].as_str().unwrap_or("This scheduled send already changed; check it in Magnus.").to_string()),
        };
    }

    let payload = if let Some(idx_str) = action.strip_prefix("opt:") {
        let Ok(idx) = idx_str.parse::<usize>() else {
            return Ok("Decide this one in the app.".into());
        };
        let opt_text = k.read(|s| {
            s.inbox
                .items()
                .get(item)
                .filter(|i| i.person == p.id)
                .and_then(|i| i.details["options"].as_array())
                .and_then(|arr| arr.get(idx))
                .and_then(|v| v.as_str())
                .map(String::from)
        });
        let Some(text) = opt_text else {
            return Ok("Decide this one in the app.".into());
        };
        json!({ "decision": "answer", "text": text, "command_id": command_id })
    } else {
        json!({ "decision": action, "scope": "once", "command_id": command_id })
    };

    let recorded_decision = payload["decision"].as_str().unwrap_or(action).to_string();
    let answer = k.respond(&p, item, &payload).await;
    Ok(match answer {
        Ok(crate::inbox::Answer::Ok | crate::inbox::Answer::Started(_)) => {
            let answered = Change::Answered { person: p.id.clone(), channel: channel.into(), item: item.into(), decision: recorded_decision.clone() };
            k.emit(&format!("person:{}", p.id), Ev::Channel(answered)).await?;
            match recorded_decision.as_str() {
                "approve" => "Approved.",
                "reject" | "decline" => "Rejected.",
                "always" => "Allowed and saved as standing rule.",
                _ => "Answered.",
            }
            .into()
        }
        Ok(crate::inbox::Answer::Conflict(m) | crate::inbox::Answer::Forbidden(m)) => m.to_string(),
        Ok(crate::inbox::Answer::NotFound) => "This ask is gone.".into(),
        Ok(crate::inbox::Answer::Invalid(_)) => "Decide this one in the app.".into(),
        Err(e) => {
            tracing::warn!("{channel}: an answer to {item} was not recorded: {e:#}");
            "Magnus could not record that. Try again in the app.".into()
        }
    })
}

/// Whether the press on `message` in `chat` may decide `item` for `b`: the
/// ask is theirs and that message is the one it was sent as.
pub fn may_decide(k: &Kernel, channel: &str, b: &Binding, item: &str, here: Option<(&str, &str)>) -> Option<super::SentAsk> {
    let sent = k.read(|s| s.channels.ask(channel, item).cloned())?;
    let mine = k.read(|s| s.inbox.items().get(item).is_some_and(|i| i.person == b.person));
    (mine && sent.person == b.person && here.is_none_or(|(c, m)| c == sent.chat && m == sent.message)).then_some(sent)
}
