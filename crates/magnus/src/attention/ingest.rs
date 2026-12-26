//! Durable batch construction on feed ingestion (Revision 2 §2.1–§2.2).

use super::{Change, DeliveryLink};
use chrono::Utc;
use serde_json::Value;

/// Build a `DeliveryBatchV1` event bound to an explicit `binding_id` and
/// optional live wait-generation resolver (`State::attention`).
pub(crate) fn build_watch_batch_for(
    owner: &str,
    binding_id: &str,
    replies: &[(String, String)],
    rest: &[&(String, Value)],
    fresh: &[&String],
    state: Option<&crate::state::State>,
) -> Option<Change> {
    let mut links: Vec<DeliveryLink> = replies
        .iter()
        .map(|(work, src)| {
            let wait_generation = state.and_then(|s| s.attention.active_waits_for_objective(work).into_iter().map(|w| w.generation).max()).unwrap_or(1);
            DeliveryLink { link_id: crate::kernel::new_id("dlink"), source_id: src.clone(), source_revision: "1".into(), target_id: work.clone(), wait_generation }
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
        binding_id: binding_id.to_string(),
        cause,
        eligible_at: Utc::now(),
        links,
        ambient_count: rest.len() as u64,
        source_refs: fresh.iter().map(|s| (*s).clone()).collect(),
    })
}
