//! Destination resolution for browser actions (rules, approval cards, and envelopes).
//!
//! Verbatim URL provenance checks were replaced by deterministic secret/PII
//! scrubbing in `compartment::query_gate` (decisions/2026-12-21-action-scoped-security-and-browser-reliability.md).
use crate::boundary::{Action, Facts};
use crate::kernel::Kernel;
use crate::state::State;
use crate::tool_registry::{is_identity_browser, navigates};

/// The host of the page a browser action acts on: the address of the run's
/// last successful navigation.
pub(crate) fn page_host(s: &State, run: &str) -> Option<String> {
    let r = s.runs.get(run)?;
    let last = r.intents.values().filter(|i| navigates(&i.tool) && i.result.as_ref().is_some_and(|res| !res.is_error)).max_by_key(|i| i.at)?;
    url::Url::parse(last.input["url"].as_str()?).ok()?.host_str().map(str::to_lowercase)
}

/// The site host configured for a signed-in browser identity.
fn identity_site(s: &State, id: &str) -> Option<String> {
    match &s.computers.get(id)?.role {
        crate::computer::Role::Identity { site } => Some(site.to_ascii_lowercase()),
        _ => None,
    }
}

impl Kernel {
    /// Where an action goes: the one reading that cards, approvals, the
    /// person's rules and the envelope all use (`asks::destinations`), and
    /// for a browser action with no address of its own, the identity's site
    /// (for signed-in browser actions) or the site of the page it acts on.
    pub(crate) fn destinations_of(&self, a: &Action, f: &Facts, shown: Option<&crate::boundary::Shown>) -> Vec<String> {
        if f.app == crate::a2a::APP && f.connector.is_none() {
            return self.outside_destinations(a);
        }
        let d = crate::asks::destinations(a, f, shown);
        if !d.is_empty() || f.app != "browser" || f.connector.is_some() {
            return d;
        }
        if is_identity_browser(&a.tool) {
            if let Some(id) = a.input["identity"].as_str().filter(|i| !i.is_empty()) {
                if let Some(site) = self.read(|s| identity_site(s, id)) {
                    return vec![site];
                }
            }
        }
        self.read(|s| page_host(s, &a.run)).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::{Change, Owner, Role};
    use crate::events::Ev;
    use crate::log::Event;
    use chrono::Utc;

    #[test]
    fn identity_site_resolves_for_browser_identity_vms_only() {
        let mut s = State::default();
        s.apply(&Event {
            seq: 1,
            at: Utc::now(),
            actor: "person:p1".into(),
            ev: Ev::Computer(Change::BrowserCreated { id: "idn_1".into(), owner: Owner::Person("p1".into()), role: Role::Identity { site: "Portal.Example.COM".into() } }),
        });
        s.apply(&Event {
            seq: 2,
            at: Utc::now(),
            actor: "kernel".into(),
            ev: Ev::Computer(Change::BrowserCreated { id: "tmp_1".into(), owner: Owner::Person("p1".into()), role: Role::Throwaway { run: "r1".into() } }),
        });
        assert_eq!(identity_site(&s, "idn_1").as_deref(), Some("portal.example.com"));
        assert_eq!(identity_site(&s, "tmp_1"), None);
        assert_eq!(identity_site(&s, "missing"), None);
    }
}
