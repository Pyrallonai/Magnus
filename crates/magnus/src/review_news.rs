//! Prior review receipts (`told`) as factual read-only data, plus boot-time
//! cleanup of the historical 2026-11-27 duplicate observation backlog.
//!
//! Runtime suppression (`already_told` / `repeat_of`) and cadence state hashing
//! (`state_unchanged`) were removed in Change 6 so changed news is never
//! silently discarded and initiative backoff lives durably in `State::attention`.

use crate::kernel::Kernel;
use crate::state::{Item, State};
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;

/// How far back prior observations/interruptions are surfaced as factual receipts.
pub const ALREADY_TOLD_DAYS: i64 = 7;
/// The shortest id that is matched as a prefix of another in historical backlog cleanup.
const MIN_ID_PREFIX_CHARS: usize = 16;
const ID_PREFIXES: [&str; 4] = ["sched_", "task_", "item_", "run_"];

/// The observations and interruptions `person` was given in the last
/// `ALREADY_TOLD_DAYS`, newest first, read or not, dismissed or not.
pub(crate) fn told<'a>(s: &'a State, person: &str, now: DateTime<Utc>) -> Vec<&'a Item> {
    let since = now - chrono::Duration::days(ALREADY_TOLD_DAYS);
    let mut items: Vec<&Item> = s.inbox.items().values().filter(|i| i.person == person && (i.kind == "observation" || i.kind == "interrupt") && i.created_at >= since).collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    items
}

fn ids(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| ID_PREFIXES.iter().any(|p| w.starts_with(p) && w.len() > p.len() + 8)).map(str::to_string).collect()
}

fn same_id(a: &str, b: &str) -> bool {
    a == b || (a.len().min(b.len()) >= MIN_ID_PREFIX_CHARS && (a.starts_with(b) || b.starts_with(a)))
}

fn repeats(what: &str, rest: &str, prior: &[&Item]) -> Option<String> {
    if let Some(i) = prior.iter().find(|i| crate::memory_index::same_fact(what, &i.summary)) {
        return Some(i.id.clone());
    }
    let named = ids(&format!("{what} {rest}"));
    if named.is_empty() {
        return None;
    }
    let mut covered = BTreeSet::new();
    for i in prior {
        covered.extend(ids(&format!("{} {}", i.summary, i.details)));
        if named.iter().all(|n| covered.iter().any(|c| same_id(n, c))) {
            return Some(i.id.clone());
        }
    }
    None
}

/// The open observations and interruptions that repeat a newer one to the
/// same person, at any age, and those of the backlog read by hand
/// (`news_backlog`) that were not kept.
pub(crate) fn repeated(s: &State) -> Vec<String> {
    let mut items: Vec<&Item> = s.inbox.items().values().filter(|i| i.kind == "observation" || i.kind == "interrupt").collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    let backlog = DateTime::parse_from_rfc3339(crate::news_backlog::BACKLOG_READ_AT).map(|t| t.with_timezone(&Utc)).ok();
    let in_backlog = |i: &Item| backlog.is_some_and(|t| i.created_at <= t) && !crate::news_backlog::KEPT_NEWS.contains(&i.id.as_str());
    let mut kept: std::collections::HashMap<&str, Vec<&Item>> = Default::default();
    let mut out = vec![];
    for i in items {
        let newer = kept.entry(i.person.as_str()).or_default();
        if i.resolution.is_none() && (in_backlog(i) || repeats(&i.summary, &i.details.to_string(), newer).is_some()) {
            out.push(i.id.clone());
        } else {
            newer.push(i);
        }
    }
    out
}

impl Kernel {
    /// Dismiss every open observation or interruption that repeats a newer
    /// one (`repeated`) at boot: the person keeps one of each.
    pub(crate) async fn dismiss_repeated_news(&self) -> anyhow::Result<usize> {
        let ids = self.read(repeated);
        let evs: Vec<(&str, crate::events::Ev)> =
            ids.iter().map(|id| ("kernel", crate::events::Ev::ItemResolved { id: id.clone(), decision: "dismiss".into(), scope: None, text: None })).collect();
        if !evs.is_empty() {
            self.emit_all(evs).await?;
        }
        Ok(ids.len())
    }
}

#[cfg(test)]
#[path = "review_news_tests.rs"]
mod tests;
