//! Durable batch construction on feed ingestion (Revision 2 §2.1–§2.2, Change 6 / R17).

use super::{Change, DeliveryLink, DeliveryTarget};
use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn revision_of_value(val: Option<&Value>) -> String {
    if let Some(v) = val {
        for field in ["revision", "historyId", "changeKey", "etag", "changed", "updated", "lastModifiedDateTime"] {
            if let Some(s) = v[field].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_string();
            }
            if let Some(n) = v[field].as_u64() {
                return n.to_string();
            }
        }
        let digest = hex::encode(Sha256::digest(v.to_string().as_bytes()));
        return format!("sha256:{}", &digest[..16]);
    }
    "unknown".into()
}

/// Build a `DeliveryBatchV1` event bound to an explicit `binding_id`, real
/// provider source revisions, explicit typed [`DeliveryTarget`]s, and projected
/// live waits from `State::attention`.
pub(crate) fn build_watch_batch_for(
    owner: &str,
    binding_id: &str,
    replies: &[(String, String)],
    all_news: &[(String, Value)],
    rest: &[&(String, Value)],
    fresh: &[&String],
    state: Option<&crate::state::State>,
) -> Option<Change> {
    let mut links: Vec<DeliveryLink> = replies
        .iter()
        .map(|(work, src)| {
            let best_wait = state.and_then(|s| s.attention.active_waits_for_objective(work).into_iter().max_by_key(|w| w.generation));
            let (wait_id, wait_generation) = match best_wait {
                Some(w) => (w.wait_id.clone(), w.generation),
                None => {
                    let rev = state.and_then(|s| s.open_work.get(work).map(|i| i.revision)).unwrap_or(0);
                    (format!("work:{work}"), rev)
                }
            };
            let val = all_news.iter().find(|(id, _)| id == src).map(|(_, v)| v);
            let source_revision = revision_of_value(val);
            DeliveryLink {
                link_id: crate::kernel::new_id("dlink"),
                source_id: src.clone(),
                source_revision,
                target_id: work.clone(),
                wait_generation,
                target: Some(DeliveryTarget::Reply { objective_id: work.clone(), wait_id, wait_generation }),
            }
        })
        .collect();
    for (src, val) in rest {
        let source_revision = revision_of_value(Some(val));
        links.push(DeliveryLink {
            link_id: crate::kernel::new_id("dlink"),
            source_id: src.clone(),
            source_revision,
            target_id: "ambient".into(),
            wait_generation: 0,
            target: Some(DeliveryTarget::Ambient { audience: "private".into() }),
        });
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
