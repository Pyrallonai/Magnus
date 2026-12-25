//! Kernel re-export of the single Rust observation wire contract from
//! `magnus_brokered_kit::observe`, plus opaque non-PII cursor reference hashing.

pub use magnus_brokered_kit::observe::{
    ChangeV1, CoverageGap, ObservationPageV1, ObserveV1, ADAPTER_GMAIL_HISTORY_V1, ADAPTER_GRAPH_MESSAGES_DELTA_V1, OBSERVE_METHOD, PROTOCOL_V1,
};
use sha2::{Digest, Sha256};

/// Hash a raw provider cursor (`historyId` or `@odata.deltaLink`) into an
/// opaque non-PII cursor reference stored in the event log while the raw
/// cursor value lives in owner-scoped erasable `public.content`.
pub fn cursor_ref(raw_cursor: &str) -> String {
    let hex = hex::encode(Sha256::digest(raw_cursor.as_bytes()));
    format!("cur_{}", &hex[..24])
}
