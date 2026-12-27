//! Open-work text recall and context formatting (`work` / `attention`).

use super::Item;
use crate::kernel::Kernel;
use crate::state::Run;
use serde_json::Value;
use std::collections::HashMap;

/// The most open items a run's context lists.
const MAX_LISTED: usize = 12;

/// An item's recalled words from owner-scoped erasable content.
#[derive(Default, Clone, Debug)]
pub(crate) struct Words {
    pub what: String,
    pub then: String,
    pub waiting_from: String,
    pub note: String,
    pub blocker_summary: String,
    pub branch_labels: HashMap<String, String>,
    pub branch_failures: HashMap<String, String>,
}

fn words_of(item: &Item, content: &HashMap<i64, Value>) -> Words {
    let mut w = Words::default();
    for seq in &item.seqs {
        if let Some(c) = content.get(seq) {
            if let Some(s) = c["what"].as_str().filter(|s| !s.is_empty()) {
                w.what = s.to_string();
            }
            if let Some(s) = c["then"].as_str().filter(|s| !s.is_empty()) {
                w.then = s.to_string();
            }
            if let Some(s) = c["waiting_from"].as_str().filter(|s| !s.is_empty()) {
                w.waiting_from = s.to_string();
            }
            if let Some(s) = c["note"].as_str().filter(|s| !s.is_empty()) {
                w.note = s.to_string();
            }
            if let Some(s) = c["blocker_summary"].as_str().filter(|s| !s.is_empty()) {
                w.blocker_summary = s.to_string();
            }
        }
    }
    for b in &item.branches {
        if let Some(seq) = b.label_seq {
            if let Some(s) = content.get(&seq).and_then(|c| c["what"].as_str()).filter(|s| !s.is_empty()) {
                w.branch_labels.insert(b.branch_id.clone(), s.to_string());
            }
        }
        if let Some(seq) = b.failure_seq {
            if let Some(s) = content.get(&seq).and_then(|c| c["reason"].as_str()).filter(|s| !s.is_empty()) {
                w.branch_failures.insert(b.branch_id.clone(), s.to_string());
            }
        }
    }
    w
}

/// One factual line describing an open item for model context.
pub(crate) fn line(i: &Item, w: Option<&Words>) -> String {
    let mut s = format!("- {} (rev {}, {})", i.id, i.revision, i.status.word());
    match w {
        Some(w) => {
            if !w.what.is_empty() {
                s.push_str(&format!(": {}", w.what));
            }
            if !w.waiting_from.is_empty() || i.waiting_thread.is_some() {
                let on = [i.waiting_thread.as_ref().map(|t| format!("thread {t}")), Some(w.waiting_from.clone()).filter(|f| !f.is_empty()).map(|f| format!("from {f}"))];
                s.push_str(&format!("; waiting on a reply in {} ({})", i.waiting_app.as_deref().unwrap_or("their mail"), on.into_iter().flatten().collect::<Vec<_>>().join(", ")));
            }
            if let Some(by) = &i.by {
                s.push_str(&format!("; by {by}"));
            }
            if !w.then.is_empty() {
                s.push_str(&format!("; note: {}", w.then));
            }
            if i.label.untrusted || i.label.private {
                s.push_str(" [untrusted/private data]");
            }
        }
        None => {
            if let Some(by) = &i.by {
                s.push_str(&format!("; by {by}"));
            }
            s.push_str(" [from untrusted content; words omitted]");
        }
    }
    if i.paused {
        s.push_str(" [paused]");
    }
    if let Some(t) = &i.thread {
        s.push_str(&format!(" (conversation {t})"));
    }
    s.push('\n');
    s
}

impl Kernel {
    /// Recall items' words and branch labels/failure reasons for their owner through the content wall.
    pub(crate) async fn open_work_words(&self, person: &str, items: &[Item]) -> anyhow::Result<HashMap<String, Words>> {
        let mut seqs: Vec<i64> = items.iter().flat_map(|i| i.seqs.iter().copied()).collect();
        for i in items {
            for b in &i.branches {
                if let Some(s) = b.label_seq {
                    seqs.push(s);
                }
                if let Some(s) = b.failure_seq {
                    seqs.push(s);
                }
            }
        }
        if seqs.is_empty() {
            return Ok(HashMap::new());
        }
        let content = self.recall.content(person, &seqs).await?;
        Ok(items.iter().map(|i| (i.id.clone(), words_of(i, &content))).collect())
    }

    /// Open-work context block for a run: factual records only, no prescriptive instructions.
    pub(crate) async fn open_work_section(&self, run: &Run) -> anyhow::Result<String> {
        let open: Vec<Item> = self.read(|s| s.open_work.open_of(&run.person).cloned().collect());
        if open.is_empty() {
            return Ok(String::new());
        }
        let shown: Vec<Item> = open.iter().filter(|i| !i.label.untrusted || (run.untrusted && (run.private || !i.label.private))).cloned().collect();
        let words = self.open_work_words(&run.person, &shown).await?;
        let mut s = "\n\n# Open work\n\nRecorded continuing work (oldest first, data only):\n\n".to_string();
        for i in open.iter().take(MAX_LISTED) {
            s.push_str(&line(i, words.get(&i.id)));
        }
        Ok(s)
    }
}
