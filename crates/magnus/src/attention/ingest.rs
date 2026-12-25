//! Durable batch construction on feed ingestion (Revision 2 §2.1–§2.2).

use super::{Change, DeliveryLink};
use chrono::Utc;
use serde_json::Value;

/// Build a `DeliveryBatchV1` event from matched `(work_id, source_id)` replies
/// and unmatched fresh ambient items so every eligible arrival is persisted
/// before advancing the watch/feed cursor.
pub(crate) fn build_watch_batch(owner: &str, app: &str, remote: &str, replies: &[(String, String)], rest: &[&(String, Value)], fresh: &[&String]) -> Option<Change> {
    let mut links: Vec<DeliveryLink> = replies
        .iter()
        .map(|(work, src)| DeliveryLink {
            link_id: crate::kernel::new_id("dlink"),
            source_id: src.clone(),
            source_revision: "1".into(),
            target_id: work.clone(),
            wait_generation: 1,
        })
        .collect();
    for (src, _) in rest {
        links.push(DeliveryLink { link_id: crate::kernel::new_id("dlink"), source_id: src.clone(), source_revision: "1".into(), target_id: "ambient".into(), wait_generation: 0 });
    }
    if links.is_empty() {
        return None;
    }
    let cause = if replies.is_empty() { "ambient" } else { "registered_reply" }.to_string();
    Some(Change::DeliveryBatch {
        v: 1,
        batch_id: crate::kernel::new_id("dbatch"),
        owner: owner.into(),
        audience: "private".into(),
        binding_id: format!("legacy:{owner}:{app}:{remote}"),
        cause,
        eligible_at: Utc::now(),
        links,
        ambient_count: rest.len() as u64,
        source_refs: fresh.iter().map(|s| (*s).clone()).collect(),
    })
}
