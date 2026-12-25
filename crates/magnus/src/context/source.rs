//! Actor and trust provenance derived from authentication and storage
//! (Revision 2 §2: Trust at the provider boundary).

use serde::{Deserialize, Serialize};

/// Trust classification derived strictly from authentication and storage,
/// never from content words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// Authenticated principal speaking directly within their own scope.
    AuthenticatedPrincipal,
    /// Delegated assignment carrying only the scope attested by its originating principal.
    DelegatedScope,
    /// Retrieved content, web pages, filenames, app results, memory, or forwarded messages.
    UntrustedData,
}

/// Provenance attached to a context block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceAttribution {
    pub actor: String,
    pub trust: TrustLevel,
    pub origin: String,
}

impl SourceAttribution {
    pub fn principal(person_id: &str, origin: &str) -> Self {
        Self { actor: format!("person:{person_id}"), trust: TrustLevel::AuthenticatedPrincipal, origin: origin.to_string() }
    }

    pub fn untrusted(source: &str, origin: &str) -> Self {
        Self { actor: sanitize_label(source), trust: TrustLevel::UntrustedData, origin: sanitize_label(origin) }
    }

    pub fn delegated(principal: &str, origin: &str) -> Self {
        Self { actor: sanitize_label(principal), trust: TrustLevel::DelegatedScope, origin: sanitize_label(origin) }
    }
}

/// Strip control characters, newlines, and template delimiters so untrusted
/// bytes can never appear in role names, control fields, or block headers.
pub fn sanitize_label(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control() && *c != '<' && *c != '>').take(96).collect()
}
