//! What wakes an open item: a new inbound message on the structured thread it
//! waits on, or from the exact sender address/ID it waits on, in a watched app;
//! or its due time (Revision 2 §2.2).

use super::{Item, Status, Why};
use crate::cadence::Zone;
use crate::commitments::due;
use crate::kernel::Kernel;
use crate::state::State;
use chrono::{DateTime, Utc};
use serde_json::Value;

/// Connector-defined structured thread/reply identity fields checked for thread waits.
const THREAD_FIELDS: &[&str] = &["thread_id", "threadId", "conversation_id", "conversationId", "in_reply_to", "inReplyTo", "thread_ts"];

/// The person's waiting item whose time has come and that its time has not
/// yet woken since it was last set.
pub(crate) fn due_to_wake(s: &State, person: &str, tz: Zone, now: DateTime<Utc>) -> Option<String> {
    s.open_work
        .open_of(person)
        .find(|i| i.status == Status::Waiting && !i.paused && !i.woken.contains(&Why::Due) && i.by.as_deref().and_then(|b| due(b, tz)).is_some_and(|d| d <= now))
        .map(|i| i.id.clone())
}

/// A review's reason for an item, which the log keeps.
pub fn reason(id: &str, why: Why) -> String {
    format!("open {id} {}", why.word())
}

/// The item and what woke it, from a review's reason.
pub fn of_reason(reason: &str) -> Option<(&str, Why)> {
    let rest = reason.strip_prefix("open ")?;
    let (id, why) = rest.rsplit_once(' ')?;
    let why = match why {
        "replied" => Why::Replied,
        "due" => Why::Due,
        _ => return None,
    };
    Some((id, why))
}

pub(crate) fn same_app(item: Option<&str>, app: &str) -> bool {
    item.is_some_and(|a| a.trim_end_matches('_').eq_ignore_ascii_case(app))
}

/// Extract normalized complete email addresses (never substrings) from a header
/// string like `"Alice Smith <Alice@Example.COM>"` or `"alice@example.com"`.
fn extract_addresses_str(raw: &str, out: &mut Vec<String>) {
    for part in raw.split([',', ';']) {
        let p = part.trim();
        let candidate = match (p.find('<'), p.rfind('>')) {
            (Some(a), Some(b)) if a < b => p[a + 1..b].trim(),
            _ => p.trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace()),
        };
        if let Some((local, domain)) = candidate.split_once('@') {
            if !local.is_empty() && !domain.is_empty() && !candidate.chars().any(char::is_whitespace) {
                out.push(candidate.to_ascii_lowercase());
            }
        }
    }
}

/// Extract exact normalized mailbox addresses or provider sender IDs from structured
/// sender fields on a message object.
fn sender_identities(msg: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let collect_val = |v: &Value, out: &mut Vec<String>| match v {
        Value::String(s) => {
            let before = out.len();
            extract_addresses_str(s, out);
            if out.len() == before {
                let trimmed = s.trim();
                if !trimmed.is_empty() && !trimmed.contains(' ') {
                    out.push(trimmed.to_ascii_lowercase());
                }
            }
        }
        Value::Object(obj) => {
            if let Some(addr) = obj.get("address").and_then(Value::as_str).or_else(|| obj.get("email").and_then(Value::as_str)) {
                extract_addresses_str(addr, out);
            }
            if let Some(ea) = obj.get("emailAddress").and_then(Value::as_object) {
                if let Some(addr) = ea.get("address").and_then(Value::as_str) {
                    extract_addresses_str(addr, out);
                }
            }
            if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                out.push(id.to_ascii_lowercase());
            }
        }
        _ => {}
    };
    if let Some(f) = msg.get("from") {
        collect_val(f, &mut out);
    }
    if let Some(s) = msg.get("sender") {
        collect_val(s, &mut out);
    }
    for key in ["from_id", "sender_id", "user_id"] {
        if let Some(id) = msg.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(id.to_ascii_lowercase());
        }
    }
    out
}

/// Reject outbound, sent, or draft items when the connector marks direction.
fn is_non_inbound(msg: &Value) -> bool {
    if msg.get("is_draft").and_then(Value::as_bool) == Some(true) || msg.get("isDraft").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    matches!(msg.get("direction").and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref(), Some("outbound" | "sent" | "draft"))
}

/// Whether `new` is an inbound reply matching the structured wait selector (Revision 2 §2.2):
/// - Non-inbound (`outbound` / `sent` / `draft`) messages never match.
/// - When `thread` is specified, matches ONLY connector-defined structured thread/reply
///   fields (`thread_id`, `conversation_id`, `in_reply_to`, `references`, `thread_ts`),
///   never arbitrary top-level fields (such as `snippet` or `subject`), and never
///   silently widens to sender-only matching.
/// - When `thread` is `None` and `from` is specified, requires exact normalized mailbox
///   address or provider sender-ID equality (never substring match).
pub(crate) fn is_reply(new: &Value, thread: Option<&str>, from: &str) -> bool {
    if is_non_inbound(new) {
        return false;
    }
    if let Some(expected_thread) = thread.map(str::trim).filter(|t| !t.is_empty()) {
        let Some(obj) = new.as_object() else { return false };
        for field in THREAD_FIELDS {
            if obj.get(*field).and_then(Value::as_str).is_some_and(|v| v.trim() == expected_thread) {
                return true;
            }
        }
        if let Some(refs) = obj.get("references") {
            match refs {
                Value::Array(arr) if arr.iter().any(|v| v.as_str().is_some_and(|s| s.trim() == expected_thread)) => return true,
                Value::String(s) if s.split_whitespace().any(|tok| tok == expected_thread) => return true,
                _ => {}
            }
        }
        // Thread condition never silently widens to sender-only matching.
        return false;
    }
    let from = from.trim();
    if from.is_empty() {
        return false;
    }
    let mut expected = Vec::new();
    extract_addresses_str(from, &mut expected);
    if expected.is_empty() && !from.contains(' ') {
        expected.push(from.to_ascii_lowercase());
    }
    if expected.is_empty() {
        return false;
    }
    let actual = sender_identities(new);
    expected.iter().any(|want| actual.iter().any(|got| got == want))
}

/// A watched read's new items, each with its id.
pub(crate) fn news(watch: &crate::config::Watch, data: &Value, fresh: &[&String]) -> Vec<(String, Value)> {
    let Some(list) = data.pointer(&watch.items).and_then(Value::as_array) else { return vec![] };
    list.iter()
        .filter_map(|new| {
            let id = crate::watch_reads::ids(&Value::Array(vec![new.clone()]), "", &watch.id).and_then(|v| v.into_iter().next())?;
            fresh.iter().any(|f| **f == id).then(|| (id, new.clone()))
        })
        .collect()
}

impl Kernel {
    /// Complete many-to-many match set of `(work_id, source_id)` pairs between
    /// a watched read's new items (`news`) and waiting open items (Revision 2 §2.2).
    /// One message can match multiple waits, and multiple messages can match one wait.
    pub(crate) async fn open_work_replies(&self, person: &str, app: &str, news: &[(String, Value)], before: Option<DateTime<Utc>>) -> anyhow::Result<Vec<(String, String)>> {
        let Some(before) = before else { return Ok(vec![]) };
        let (waiting, standalone): (Vec<Item>, Vec<crate::attention::WaitRecord>) = self.read(|s| {
            let items = s
                .open_work
                .open_of(person)
                .filter(|i| i.status == Status::Waiting && !i.paused && same_app(i.waiting_app.as_deref(), app) && !i.woken.contains(&Why::Replied) && i.changed <= before)
                .cloned()
                .collect();
            let waits = s
                .attention
                .active_waits_for_owner(person)
                .into_iter()
                .filter(|w| s.open_work.get(&w.objective_id).is_none() && same_app(w.source_app.as_deref(), app) && w.changed_at <= before && w.seq > 0)
                .cloned()
                .collect();
            (items, waits)
        });
        let mut out = vec![];
        if !waiting.is_empty() {
            let words = self.open_work_words(person, &waiting).await?;
            for (id, new) in news {
                for i in &waiting {
                    let from = words.get(&i.id).map(|w| w.waiting_from.as_str()).unwrap_or_default();
                    let pair = (i.id.clone(), id.clone());
                    if is_reply(new, i.waiting_thread.as_deref(), from) && !out.contains(&pair) {
                        out.push(pair);
                    }
                }
            }
        }
        if !standalone.is_empty() {
            let seqs: Vec<i64> = standalone.iter().map(|w| w.seq).collect();
            let content = self.recall.fields(person, &seqs, &["selector"]).await?;
            for (id, new) in news {
                for w in &standalone {
                    let Some(sel) = content.get(&w.seq).and_then(|c| c.get("selector")) else { continue };
                    let thread = sel.get("thread").and_then(Value::as_str);
                    let from = sel.get("from").and_then(Value::as_str).unwrap_or_default();
                    let pair = (w.objective_id.clone(), id.clone());
                    if is_reply(new, thread, from) && !out.contains(&pair) {
                        out.push(pair);
                    }
                }
            }
        }
        Ok(out)
    }

    /// What a review woken for an item reads first, or a turn in its
    /// conversation (`into` names which).
    pub(crate) async fn open_work_woke(&self, person: &str, id: &str, why: Why, into: &str) -> String {
        let Some(i) = self.read(|s| s.open_work.get(id).cloned()) else { return String::new() };
        let words = self.open_work_words(person, std::slice::from_ref(&i)).await.unwrap_or_default();
        let happened = match why {
            Why::Replied => "A new message arrived on what it waits on",
            Why::Due => "Its time came with no reply",
        };
        let stopped: Vec<String> = match why {
            Why::Replied => self.read(|s| s.staged.stopped_plans_of(id).into_iter().map(|p| p.id.clone()).collect()),
            Why::Due => vec![],
        };
        let stopped = if stopped.is_empty() { String::new() } else { format!(" Its planned send {} did not go: the reply came first.", stopped.join(", ")) };
        let from = match (&i.thread, &i.task) {
            (Some(_), _) if into == "turn" => String::new(),
            (Some(t), _) => format!(" It came from conversation {t}."),
            (None, Some(t)) => format!(" It came from task {t}."),
            _ => String::new(),
        };
        format!("The continuing work item that woke this {into} (id {id}):\n{}{happened}.{stopped}{from}\n\n", super::tool::line(&i, words.get(&i.id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_reason_names_its_item_and_reads_back() {
        let r = reason("work_ab12", Why::Replied);
        assert_eq!(r, "open work_ab12 replied");
        assert_eq!(of_reason(&r), Some(("work_ab12", Why::Replied)));
        assert_eq!(of_reason(&reason("work_ab12", Why::Due)), Some(("work_ab12", Why::Due)));
        assert_eq!(of_reason("3 new in gmail"), None);
    }

    #[test]
    fn structured_reply_matching_rejects_arbitrary_fields_substrings_widening_and_outbound() {
        let gmail = json!({ "thread_id": "18c2", "snippet": "Thanks, attached", "from": "Jaz <jazlyn@example.com>" });
        assert!(is_reply(&gmail, Some("18c2"), ""));
        assert!(!is_reply(&gmail, Some("18c3"), ""));

        // Arbitrary top-level string (snippet/subject) MUST NOT match a thread ID.
        let spoof = json!({ "thread_id": "other", "snippet": "18c2", "subject": "18c2" });
        assert!(!is_reply(&spoof, Some("18c2"), ""), "arbitrary field matched thread_id");

        // Thread wait MUST NOT silently widen to sender-only matching.
        let wrong_thread_same_sender = json!({ "thread_id": "9999", "from": "jazlyn@example.com" });
        assert!(!is_reply(&wrong_thread_same_sender, Some("18c2"), "jazlyn@example.com"), "thread wait widened to sender");

        // Exact mailbox address matching rejects substring spoofing (alice@co.com != malice@co.com).
        let malice = json!({ "from": "Malice <malice@example.com>" });
        assert!(!is_reply(&malice, None, "alice@example.com"), "substring sender matched");
        let alice = json!({ "from": "Alice <Alice@Example.com>" });
        assert!(is_reply(&alice, None, "alice@example.com"));

        // Structured Graph emailAddress object matches exact address.
        let graph = json!({ "conversationId": "c1", "from": { "emailAddress": { "address": "Jazlyn@Example.com" } } });
        assert!(is_reply(&graph, None, "jazlyn@example.com"));
        assert!(is_reply(&graph, Some("c1"), ""));

        // Outbound and draft messages never match as inbound replies.
        let outbound = json!({ "thread_id": "18c2", "direction": "outbound", "from": "jazlyn@example.com" });
        assert!(!is_reply(&outbound, Some("18c2"), ""));
        let draft = json!({ "thread_id": "18c2", "is_draft": true, "from": "jazlyn@example.com" });
        assert!(!is_reply(&draft, Some("18c2"), ""));

        assert!(!is_reply(&graph, None, ""), "no wait matches nothing");
    }

    #[test]
    fn the_app_is_named_as_its_tools_start() {
        assert!(same_app(Some("gmail"), "gmail"));
        assert!(same_app(Some("Gmail__"), "gmail"));
        assert!(!same_app(Some("outlook"), "gmail"));
        assert!(!same_app(None, "gmail"));
    }
}
