//! Built-in baseline Cedar policy rollout templates for enterprise admins (Phase 5C).
//!
//! Exposed read-only via `GET /v1/admin/policy/templates` so an admin can preview
//! and apply a validated starting org policy layer in a single pass instead of
//! authoring Cedar syntax from scratch.

use serde::Serialize;

/// One validated baseline org policy template.
#[derive(Clone, Debug, Serialize)]
pub struct PolicyTemplate {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub recommended_grace_window_secs: u64,
    pub auto_review_acts: bool,
    pub cedar: &'static str,
}

const CONSERVATIVE_CEDAR: &str = r#"permit(principal, action == Action::"execute", resource)
  when { resource.risk == "read" || resource.risk == "sandbox" };
permit(principal, action == Action::"request_approval", resource);
"#;

const STANDARD_GRACE_CEDAR: &str = r#"permit(principal, action == Action::"execute", resource)
  when { resource.risk == "read" || resource.risk == "reversible_write" || resource.risk == "sandbox" };
permit(principal, action == Action::"request_approval", resource);
"#;

const AUTONOMOUS_INTERNAL_CEDAR: &str = r#"permit(principal, action == Action::"execute", resource)
  when { resource.risk == "read" || resource.risk == "reversible_write" || resource.risk == "sandbox" };
permit(principal, action == Action::"execute", resource)
  when { resource.risk == "irreversible" && resource.audience == "internal" };
permit(principal, action == Action::"request_approval", resource);
"#;

/// All built-in validated org policy rollout presets.
pub fn all() -> Vec<PolicyTemplate> {
    vec![
        PolicyTemplate {
            id: "conservative_readonly",
            title: "Conservative (Read & Draft Only)",
            summary: "Magnus reads connected apps, uses its sandbox, and drafts work privately. Every write or external send asks first.",
            recommended_grace_window_secs: 600,
            auto_review_acts: false,
            cedar: CONSERVATIVE_CEDAR,
        },
        PolicyTemplate {
            id: "standard_tier2_grace",
            title: "Standard (Reversible Writes + Undo Grace)",
            summary: "Magnus performs reads, reversible writes, and sandbox work autonomously; external sends ask once or run under standing rules with a 5-minute undo window.",
            recommended_grace_window_secs: 300,
            auto_review_acts: true,
            cedar: STANDARD_GRACE_CEDAR,
        },
        PolicyTemplate {
            id: "autonomous_internal",
            title: "Autonomous Internal Operations",
            summary: "Permits reads, reversible writes, sandbox work, and internal-audience actions automatically while keeping public external sends and financial actions gated.",
            recommended_grace_window_secs: 180,
            auto_review_acts: true,
            cedar: AUTONOMOUS_INTERNAL_CEDAR,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_policy_template_validates_as_cedar() {
        let templates = all();
        assert_eq!(templates.len(), 3);
        for t in templates {
            crate::policy::validate(t.cedar).unwrap_or_else(|e| panic!("template {} failed Cedar validation: {e}", t.id));
        }
    }
}
