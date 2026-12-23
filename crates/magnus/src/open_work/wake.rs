//! What wakes an open item: a new message on the thread it waits on, or
//! from the sender it waits on, in a watched app; or its time.

use super::{Item, Status, Why};
use crate::cadence::Zone;
use crate::commitments::due;
use crate::kernel::Kernel;
use crate::state::State;
use chrono::{DateTime, Utc};
use serde_json::Value;

/// The person's waiting item whose time has come and that its time has not
/// yet woken since it was last set.
pub(crate) fn due_to_wake(s: &State, person: &str, tz: Zone, now: DateTime<Utc>) -> Option<String> {
    s.open_work
        .open_of(person)
        .find(|i| i.status == Status::Waiting && !i.woken.contains(&Why::Due) && i.by.as_deref().and_then(|b| due(b, tz)).is_some_and(|d| d <= now))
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

/// Whether one of an app's new items is a reply the item waits on: it
/// carries the waited-for thread id as one of its values, or comes from
/// the waited-for sender.
pub(crate) fn is_reply(new: &Value, thread: Option<&str>, from: &str) -> bool {
    let has = |v: &Value| v.as_object().is_some_and(|o| o.values().any(|x| x.as_str().is_some_and(|x| Some(x) == thread)));
    let sender = new.get("from").map(|f| f.to_string().to_lowercase()).unwrap_or_default();
    (thread.is_some() && has(new)) || (!from.is_empty() && sender.contains(&from.to_lowercase()))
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
    /// The open items a watched read's new items (`news`) reply to, each
    /// with the new item's id: those waiting in this app and not woken by
    /// a reply since they were last set. `before` is when the app was last
    /// read before this read: what is new now arrived after it, so an item
    /// set after it is not answered by what is new (that is Magnus's own
    /// message, sent as it set the item); the next read's news is.
    pub(crate) async fn open_work_replies(&self, person: &str, app: &str, news: &[(String, Value)], before: Option<DateTime<Utc>>) -> anyhow::Result<Vec<(String, String)>> {
        let Some(before) = before else { return Ok(vec![]) };
        let waiting: Vec<Item> = self.read(|s| {
            s.open_work
                .open_of(person)
                .filter(|i| i.status == Status::Waiting && same_app(i.waiting_app.as_deref(), app) && !i.woken.contains(&Why::Replied) && i.changed <= before)
                .cloned()
                .collect()
        });
        if waiting.is_empty() {
            return Ok(vec![]);
        }
        let words = self.open_work_words(person, &waiting).await?;
        let mut out = vec![];
        for (id, new) in news {
            for i in &waiting {
                let from = words.get(&i.id).map(|w| w.waiting_from.as_str()).unwrap_or_default();
                if is_reply(new, i.waiting_thread.as_deref(), from) && !out.iter().any(|(o, _)| o == &i.id) {
                    out.push((i.id.clone(), id.clone()));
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
        format!("The open work that woke this {into}:\n{}{happened}. Its id for work_status is {id}.{stopped}{from}\n\n", super::tool::line(&i, words.get(&i.id)))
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
    fn a_reply_is_on_the_thread_or_from_the_sender() {
        let gmail = json!({ "thread_id": "18c2", "snippet": "Thanks, attached" });
        assert!(is_reply(&gmail, Some("18c2"), ""));
        assert!(!is_reply(&gmail, Some("18c3"), ""));
        let outlook = json!({ "message_id": "m9", "conversation_id": "c1", "from": "Jazlyn@Example.com" });
        assert!(is_reply(&outlook, None, "jazlyn@example.com"));
        assert!(is_reply(&outlook, Some("c1"), ""));
        assert!(!is_reply(&outlook, None, "emely@example.com"));
        assert!(!is_reply(&outlook, None, ""), "no wait matches nothing");
    }

    #[test]
    fn the_app_is_named_as_its_tools_start() {
        assert!(same_app(Some("gmail"), "gmail"));
        assert!(same_app(Some("Gmail__"), "gmail"));
        assert!(!same_app(Some("outlook"), "gmail"));
        assert!(!same_app(None, "gmail"));
    }
}
