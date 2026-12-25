//! Ambient background staging boundary (Revision 2 §1, §2.0).
//!
//! Semantic pre-triage, keyword urgency lists, category classifiers, and hidden
//! triage helper LLM calls are removed: Magnus owns judgment over relevance and
//! priority. The runtime enforces only isolation, staging boundaries, and
//! capacity limits (`wake_budget`).

/// Returns `true` iff a staging target is allowed for an ambient background run:
/// strictly Magnus-held drafts/cards only—never external native drafts that
/// sync unreviewed to user devices.
pub fn ambient_staging_allowed(is_magnus_held: bool) -> bool {
    is_magnus_held
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambient_staging_is_magnus_held_only() {
        assert!(ambient_staging_allowed(true));
        assert!(!ambient_staging_allowed(false));
    }
}
