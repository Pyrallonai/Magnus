//! Canonical observation feed binding (`FeedKey`, Revision 2 §2.0).
//!
//! Binds a feed to `(owner, connector, slot, connection_generation, subject_ref,
//! source_id, scope_digest, definition_revision)`. Equivalent selector arguments
//! in any JSON key order produce the same digest; pagination tokens never alter
//! feed identity.

use crate::config::ObservationDescriptor;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Keys that represent ephemeral pagination state and must never alter feed identity.
const PAGINATION_KEYS: &[&str] = &["pageToken", "page_token", "next_page_token", "@odata.nextLink", "nextLink", "cursor", "continuation_ref", "page_ref"];

/// Produce a deterministic canonical JSON value with object keys sorted and
/// pagination tokens stripped.
pub fn canonicalize_selector(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().filter(|k| !PAGINATION_KEYS.contains(&k.as_str())).collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                if let Some(val) = m.get(k) {
                    out.insert(k.clone(), canonicalize_selector(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_selector).collect()),
        other => other.clone(),
    }
}

/// Deterministic SHA-256 digest of a canonicalized resource selector.
pub fn canonical_scope_digest(selector: &Value) -> String {
    let canonical = canonicalize_selector(selector);
    let bytes = canonical.to_string();
    let hex = hex::encode(Sha256::digest(bytes.as_bytes()));
    format!("scope_{}", &hex[..32])
}

/// Deterministic revision hash of an [`ObservationDescriptor`]. Changing the
/// adapter kind, protocol version, selector, field mapping, or pagination
/// contract produces a new `definition_revision`.
pub fn definition_revision(desc: &ObservationDescriptor) -> String {
    let scope = canonical_scope_digest(&desc.resource_selector);
    let payload = format!(
        "v1|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        desc.source_id, desc.protocol_version, desc.adapter_kind, scope, desc.identity_field, desc.revision_field, desc.direction_field, desc.receipt_time_field, desc.pagination
    );
    let hex = hex::encode(Sha256::digest(payload.as_bytes()));
    format!("def_{}", &hex[..24])
}

/// Unique kernel binding for one observation feed instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedKey {
    pub owner: String,
    pub connector: String,
    pub slot: String,
    pub connection_generation: u64,
    pub subject_ref: String,
    pub source_id: String,
    pub scope_digest: String,
    pub definition_revision: String,
}

impl FeedKey {
    pub fn from_descriptor(owner: &str, connector: &str, slot: &str, connection_generation: u64, subject_ref: &str, desc: &ObservationDescriptor) -> Self {
        Self {
            owner: owner.to_string(),
            connector: connector.to_string(),
            slot: slot.to_string(),
            connection_generation,
            subject_ref: subject_ref.to_string(),
            source_id: desc.source_id.clone(),
            scope_digest: canonical_scope_digest(&desc.resource_selector),
            definition_revision: definition_revision(desc),
        }
    }

    /// Deterministic non-PII binding ID (`feed_<32 hex>`).
    pub fn binding_id(&self) -> String {
        let mut h = Sha256::new();
        for part in [
            self.owner.as_str(),
            self.connector.as_str(),
            self.slot.as_str(),
            &self.connection_generation.to_string(),
            self.subject_ref.as_str(),
            self.source_id.as_str(),
            self.scope_digest.as_str(),
            self.definition_revision.as_str(),
        ] {
            h.update((part.len() as u64).to_be_bytes());
            h.update(part.as_bytes());
        }
        format!("feed_{}", &hex::encode(h.finalize())[..32])
    }
}
