//! Rules a person accepted, compiled to Cedar. A rule covers an action only
//! by a deterministic match on its connector, tool and every destination:
//! neither the reviewer nor the working model decides that. A rule the model
//! proposed covers nothing until its person accepts it, and words with no
//! compiled match cover nothing at all. A rule allows automatically, asks
//! first or blocks; ask first wins over allow, and block over both. The
//! hard denials are here too, because they are what no rule or grant can
//! reach.
use crate::api::{err, internal, who};
use crate::boundary::{Action, Facts, Issuer, Shown};
use crate::events::Ev;
use crate::extract::Caller;
use crate::kernel::Kernel;
use crate::policy::{self, ToolFacts};
use crate::state::Run;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A vault value shorter than this could be an ordinary word.
const MIN_SECRET_BYTES: usize = 8;
/// Maximum undo grace window (in seconds) allowed on a standing mandate rule.
pub const MAX_GRACE_WINDOW_SECS: u64 = 3600;
/// Maximum per-action financial USD cap allowed on a Tier-3 standing rule.
pub const MAX_RULE_FINANCIAL_USD: f64 = 10_000.0;
/// Input fields that name whose account an action works on.
const ACCOUNT_FIELDS: [&str; 7] = ["account", "account_id", "as_user", "on_behalf_of", "impersonate", "user_id", "mailbox"];

/// What a matching rule does. A rule recorded before effects existed allowed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    #[default]
    Allow,
    Ask,
    Block,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Compiled {
    pub connector: String,
    /// Empty matches every tool of the connector (ask and block only).
    pub tool: String,
    /// Empty matches every destination for an ask or a block, and only an
    /// action with no destination for an allow (`allow_covers`).
    pub destinations: Vec<String>,
    pub once: bool,
    pub cedar: String,
    #[serde(default)]
    pub effect: Effect,
    /// Optional undo grace window (seconds) before dispatching a covered stageable action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_window_secs: Option<u64>,
    /// Optional blast-radius authority tier (`1`, `2`, or `3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<u8>,
    /// Optional per-action USD cap for bounded financial mandates (`Risk::Financial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_financial_usd: Option<f64>,
    /// Optional UTC expiration instant after which the rule no longer covers actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    Proposed {
        id: String,
        person: String,
        compiled: Option<Compiled>,
        /// The person's own words; content, so it may be erased.
        #[serde(default)]
        words: Option<String>,
    },
    Accepted {
        id: String,
    },
    /// Its person changed what it says or matches. It keeps its acceptance.
    Edited {
        id: String,
        person: String,
        compiled: Option<Compiled>,
        #[serde(default)]
        words: Option<String>,
    },
    Used {
        id: String,
        run: String,
        call_id: String,
    },
    Removed {
        id: String,
    },
}

#[derive(Serialize, Clone, Debug)]
pub struct Rule {
    pub id: String,
    pub person: String,
    pub compiled: Option<Compiled>,
    pub words: Option<String>,
    pub accepted: bool,
    pub used: u32,
}

impl Rule {
    pub(crate) fn live(&self) -> bool {
        self.live_at(chrono::Utc::now())
    }

    pub(crate) fn live_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.accepted && self.compiled.as_ref().is_some_and(|c| !(c.once && self.used > 0) && c.expires_at.is_none_or(|exp| exp > now))
    }

    /// What it does when it matches; words alone allow nothing.
    pub fn effect(&self) -> Effect {
        self.compiled.as_ref().map_or(Effect::Allow, |c| c.effect)
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Ledger(BTreeMap<String, Rule>);

/// Their rules go, with their words: the log's copy of the words is
/// deleted with the rest of their content, and the state's copy with it.
impl crate::forget::Forget for Ledger {
    fn forget(&mut self, who: &crate::forget::Erased) {
        self.0.retain(|_, r| !who.is(&r.person));
    }
}

impl Ledger {
    pub fn apply(&mut self, c: &Change) {
        match c {
            Change::Proposed { id, person, compiled, words } => {
                self.0.insert(id.clone(), Rule { id: id.clone(), person: person.clone(), compiled: compiled.clone(), words: words.clone(), accepted: false, used: 0 });
            }
            Change::Edited { id, compiled, words, .. } => {
                if let Some(r) = self.0.get_mut(id) {
                    r.compiled = compiled.clone();
                    r.words = words.clone();
                    r.used = 0;
                }
            }
            Change::Accepted { id } => {
                if let Some(r) = self.0.get_mut(id) {
                    r.accepted = true;
                }
            }
            Change::Used { id, .. } => {
                if let Some(r) = self.0.get_mut(id) {
                    r.used += 1;
                }
            }
            Change::Removed { id } => {
                self.0.remove(id);
            }
        }
    }

    pub fn of(&self, person: &str) -> Vec<Rule> {
        self.0.values().filter(|r| r.person == person).cloned().collect()
    }

    /// The ids of every rule, anyone's, made for one app.
    pub fn made_for(&self, app: &str) -> Vec<String> {
        self.0.values().filter(|r| r.compiled.as_ref().is_some_and(|c| c.connector == app)).map(|r| r.id.clone()).collect()
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Rule> {
        self.0.get(id)
    }

    /// Count active rules and cumulative rule invocations across all people.
    pub fn count_live(&self) -> (usize, u64) {
        let mut live = 0usize;
        let mut uses = 0u64;
        for r in self.0.values() {
            if r.live() {
                live += 1;
            }
            uses = uses.saturating_add(u64::from(r.used));
        }
        (live, uses)
    }
}

/// An address as a rule and an action both name it: an email address, a
/// web address's host, or the text itself, lowercase.
pub(crate) fn normalized(destination: &str) -> String {
    let d = destination.trim();
    if let Some(a) = crate::tools::addresses_in(d).into_iter().next() {
        return a;
    }
    match url::Url::parse(d) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u.host_str().map(str::to_lowercase).unwrap_or_default(),
        _ => d.to_lowercase(),
    }
}

/// A string as Cedar source.
fn quoted(s: &str) -> Result<String, String> {
    serde_json::to_string(s).map_err(|e| e.to_string())
}

/// Tool wildcard that matches only `reversible_write` tools on a named connector.
pub const REVERSIBLE_TOOLS_WILDCARD: &str = "*:reversible";

/// The match, as Cedar. An allow is narrow: one tool (or `*:reversible` for
/// reversible writes only), and the destinations it names. One that names none
/// covers only actions that reach no destination (`Kernel::covering_rule`), so
/// it never answers case 3 (2026-11-28-gates-beyond-the-invariants). An ask or
/// a block may be as wide as one connector, because widening either only makes
/// the agent do less.
pub fn compile(person: &str, connector: &str, tool: &str, destinations: &[String], once: bool, effect: Effect) -> Result<Compiled, String> {
    if connector.is_empty() {
        return Err("a rule names a connector".to_string());
    }
    if effect == Effect::Allow && tool.is_empty() {
        return Err("a rule that allows names a connector and a tool".to_string());
    }
    let reversible_group = effect == Effect::Allow && tool == REVERSIBLE_TOOLS_WILDCARD;
    let mut patterns = Vec::with_capacity(destinations.len());
    for d in destinations {
        patterns.push(crate::rule_patterns::DestinationPattern::parse(d, effect)?);
    }
    let destinations: Vec<String> = patterns.iter().map(crate::rule_patterns::DestinationPattern::canonical).collect();
    let scope = if tool.is_empty() || reversible_group { format!("resource in App::{}", quoted(connector)?) } else { format!("resource == Tool::{}", quoted(tool)?) };
    let mut when = vec![format!("resource in App::{}", quoted(connector)?)];
    if reversible_group {
        when.push(format!("resource.risk == {}", quoted("reversible_write")?));
    }
    if !patterns.is_empty() {
        let mut clauses = Vec::new();
        let mut exact = Vec::new();
        for pat in &patterns {
            match pat {
                crate::rule_patterns::DestinationPattern::Exact(e) => exact.push(e.as_str()),
                other => clauses.push(other.to_cedar_clause()?),
            }
        }
        if !exact.is_empty() {
            let list = exact.iter().map(|d| quoted(d)).collect::<Result<Vec<_>, _>>()?.join(", ");
            clauses.push(format!("[{list}].contains(context.destination)"));
        }
        when.push(if clauses.len() == 1 { clauses.remove(0) } else { format!("({})", clauses.join(" || ")) });
    }
    let cedar = format!("permit(principal == Person::{}, action == Action::\"execute\", {scope}) when {{ {} }};", quoted(person)?, when.join(" && "));
    policy::validate(&cedar).map_err(|e| e.to_string())?;
    let once = once && effect == Effect::Allow;
    let compiled = Compiled {
        connector: connector.to_string(),
        tool: tool.to_string(),
        destinations,
        once,
        cedar,
        effect,
        grace_window_secs: None,
        tier: None,
        max_financial_usd: None,
        expires_at: None,
    };
    crate::rule_patterns::verify_compiled(person, &compiled, &patterns)?;
    Ok(compiled)
}

/// Whether an allow rule covers an action reaching `destinations`. One that
/// names destinations covers an action whose every destination it names;
/// one that names none covers only an action that reaches none, so it never
/// widens to a recipient (and never answers case 3, which always has one).
pub(crate) fn allow_covers(c: &Compiled, person: &crate::config::Person, facts: &ToolFacts, destinations: &[String]) -> bool {
    if destinations.is_empty() {
        return c.destinations.is_empty() && policy::rule_covers(&c.cedar, person, facts, "").unwrap_or(false);
    }
    !c.destinations.is_empty()
        && destinations
            .iter()
            .all(|d| policy::rule_covers(&c.cedar, person, facts, d).unwrap_or(false) && crate::rule_patterns::compiled_destinations_match(&c.destinations, c.effect, d))
}

/// Whether an allow rule answers an ask as its person's approval. Case 3
/// (`new_destination`) asks unless a rule covers it, and only a rule that
/// names destinations does: one that names none never answers it, even
/// where the action names no destination the server can read (a command
/// with network, whose hosts it cannot see).
pub(crate) fn rule_answers(c: &Compiled, person: &crate::config::Person, facts: &ToolFacts, destinations: &[String], new_destination: bool) -> bool {
    !(new_destination && c.destinations.is_empty()) && allow_covers(c, person, facts, destinations)
}

fn strings<'a>(v: &'a Value, key: &'a str, out: &mut Vec<(&'a str, &'a str)>) {
    match v {
        Value::String(s) => out.push((key, s)),
        Value::Array(a) => a.iter().for_each(|x| strings(x, key, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| strings(x, k, out)),
        _ => {}
    }
}

fn discloses(text: &str, secret: &str) -> bool {
    secret.len() >= MIN_SECRET_BYTES && crate::vault::redact(text, secret) != text
}

/// The tokens inside a stored value: the whole of it, or a sign-in's tokens.
fn secret_values(raw: &str) -> Vec<String> {
    let mut out = vec![raw.to_string()];
    if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(raw) {
        out.extend(o.iter().filter(|(k, _)| k.contains("token")).filter_map(|(_, v)| v.as_str().map(String::from)));
    }
    out
}

/// Extract a positive USD amount from an action's input if unambiguously present.
pub(crate) fn extract_financial_usd(input: &Value) -> Option<f64> {
    let raw = input.get("amount_usd").and_then(Value::as_f64).or_else(|| {
        let cur = input.get("currency").and_then(Value::as_str).map(str::to_ascii_uppercase);
        if cur.as_deref() == Some("USD") || cur.is_none() {
            input.get("amount").and_then(Value::as_f64).or_else(|| input.get("amount_cents").and_then(Value::as_f64).map(|c| c / 100.0))
        } else {
            None
        }
    })?;
    (raw.is_finite() && raw > 0.0).then_some(raw)
}

impl Kernel {
    /// The accepted rule that covers this action, if one matches exactly.
    /// For case 3 (`new_destination`), only a rule that names destinations.
    /// For `Risk::Financial`, only a rule that explicitly declares `max_financial_usd`
    /// covering the action's unambiguously extracted positive USD amount.
    pub(crate) fn covering_rule(&self, a: &Action, run: &Run, f: &Facts, shown: Option<&Shown>, new_destination: bool) -> Option<String> {
        let destinations = self.destinations_of(a, f, shown);
        let person = self.person(&run.person)?;
        let facts = ToolFacts::from(f);
        let financial = f.risk == crate::tools::Risk::Financial;
        let charge_usd = financial.then(|| extract_financial_usd(&a.input)).flatten();
        if financial && charge_usd.is_none() {
            return None;
        }
        let rules = self.rules_for(&run.person);
        rules.into_iter().filter(|r| r.live() && r.effect() == Effect::Allow).find_map(|r| {
            let c = r.compiled.as_ref()?;
            if c.once && self.read(|s| s.staged.has_active_grace_for_rule(&r.id)) {
                return None;
            }
            if financial {
                let cap = c.max_financial_usd?;
                if charge_usd.is_none_or(|amt| amt > cap) {
                    return None;
                }
            }
            rule_answers(c, &person, &facts, &destinations, new_destination).then_some(r.id)
        })
    }

    /// Denied whatever a policy, grant, rule or approval says, and never
    /// asked: disclosing a credential, or reaching another person's account
    /// or computer. Only what the model asked for is judged here; what a
    /// run may use at all is `run::admission`, before it.
    pub(crate) fn hard_denial(&self, a: &Action, run: &Run) -> Option<String> {
        if a.issuer != Issuer::Model {
            return None;
        }
        // A write whose attempt may have reached the app is not made again
        // blindly, and no one is asked (spec rev 140: a retry never asks).
        if run.intents.values().any(|i| i.tool == a.tool && i.input == a.input && i.result.as_ref().is_some_and(|r| r.status == "unknown")) {
            return Some(format!(
                "{} was already attempted with this input and may have happened; it is not made again. Check whether it happened before trying anything else",
                a.tool
            ));
        }
        let text = a.input.to_string();
        for name in self.vault.names().unwrap_or_default() {
            let Ok(Some(secret)) = self.vault.get(&name) else { continue };
            if secret_values(secret.expose()).iter().any(|v| discloses(&text, v)) {
                return Some(format!("{} would disclose a stored credential, which nothing can permit", a.tool));
            }
        }
        let mut found = Vec::new();
        strings(&a.input, "", &mut found);
        for (key, value) in found {
            let foreign_computer = self.read(|s| s.computers.get(value).is_some_and(|c| matches!(&c.owner, crate::computer::Owner::Person(p) if *p != run.person)));
            if foreign_computer {
                return Some(format!("{} reaches another person's computer, which nothing can permit", a.tool));
            }
            if ACCOUNT_FIELDS.contains(&key) && value != run.person && self.person(value).is_some() {
                return Some(format!("{} reaches another person's account, which nothing can permit", a.tool));
            }
        }
        None
    }
}

/// The longest plain-word rule kept.
const MAX_WORDS_CHARS: usize = 2000;

#[derive(Deserialize)]
struct NewRule {
    connector: Option<String>,
    tool: Option<String>,
    #[serde(default)]
    destinations: Vec<String>,
    #[serde(default)]
    once: bool,
    #[serde(default)]
    effect: Effect,
    /// What the person wrote, in their own words.
    words: Option<String>,
    /// Leaves it waiting for its person's acceptance.
    #[serde(default)]
    proposed: bool,
    #[serde(default)]
    grace_window_secs: Option<u64>,
    #[serde(default)]
    tier: Option<u8>,
    #[serde(default)]
    max_financial_usd: Option<f64>,
    #[serde(default)]
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl NewRule {
    /// Its words and its match, or why it cannot be kept.
    fn parts(&self, person: &str) -> Result<(Option<String>, Option<Compiled>), String> {
        let words = self.words.as_deref().map(str::trim).filter(|w| !w.is_empty()).map(String::from);
        if words.as_ref().is_some_and(|w| w.chars().count() > MAX_WORDS_CHARS) {
            return Err(format!("a rule is at most {MAX_WORDS_CHARS} characters"));
        }
        let connector = self.connector.as_deref().map(str::trim).filter(|c| !c.is_empty());
        let compiled = match connector {
            Some(c) => {
                let mut compiled = compile(person, c, self.tool.as_deref().unwrap_or_default().trim(), &self.destinations, self.once, self.effect)?;
                if let Some(secs) = self.grace_window_secs {
                    if secs > MAX_GRACE_WINDOW_SECS {
                        return Err(format!("grace_window_secs must be at most {MAX_GRACE_WINDOW_SECS}"));
                    }
                    if self.effect == Effect::Allow && secs > 0 {
                        compiled.grace_window_secs = Some(secs);
                    }
                }
                if let Some(tier) = self.tier {
                    if !(1..=3).contains(&tier) {
                        return Err("tier must be 1, 2, or 3".into());
                    }
                    compiled.tier = Some(tier);
                }
                if let Some(cap) = self.max_financial_usd {
                    if !cap.is_finite() || cap <= 0.0 || cap > MAX_RULE_FINANCIAL_USD {
                        return Err(format!("max_financial_usd must be between 0 and {MAX_RULE_FINANCIAL_USD}"));
                    }
                    if self.effect == Effect::Allow {
                        compiled.max_financial_usd = Some(cap);
                    }
                }
                compiled.expires_at = self.expires_at;
                Some(compiled)
            }
            None => None,
        };
        if words.is_none() && compiled.is_none() {
            return Err("a rule says something in words or names what it matches".to_string());
        }
        Ok((words, compiled))
    }
}

/// Minimum identical approvals before suggesting a standing allow rule for irreversible actions.
const TRUST_GRADUATION_MIN_APPROVALS: usize = 3;
/// Minimum identical approvals before suggesting a standing allow rule for reversible writes.
const TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS: usize = 2;

pub fn router() -> Router<Arc<Kernel>> {
    Router::new()
        .route("/v1/rules", get(list).post(add))
        .route("/v1/rules/suggestions", get(suggestions))
        .route("/v1/rules/{id}", put(edit).delete(remove))
        .route("/v1/rules/{id}/accept", post(accept))
}

async fn list(State(k): State<Arc<Kernel>>, h: HeaderMap) -> Response {
    match who(&k, &h).await {
        Ok(p) => Json(json!({ "rules": k.read(|s| s.rules.of(&p.id)) })).into_response(),
        Err(r) => *r,
    }
}

/// Compute graduation suggestions for a person from their approval history.
pub(crate) fn suggestions_for(s: &crate::state::State, person_id: &str) -> Vec<Value> {
    use std::collections::BTreeSet;
    let existing: Vec<Rule> = s.rules.of(person_id).into_iter().filter(|r| r.live() && r.effect() == Effect::Allow).collect();
    let is_covered = |connector: &str, tool: &str, reversible: bool, dest: &str| {
        existing.iter().any(|r| {
            r.compiled.as_ref().is_some_and(|c| {
                c.connector == connector
                    && (c.tool == tool || (reversible && c.tool == REVERSIBLE_TOOLS_WILDCARD))
                    && crate::rule_patterns::compiled_destinations_match(&c.destinations, c.effect, dest)
            })
        })
    };
    type SuggestionKey = (String, String, String);
    type PatternStats = (usize, bool, BTreeSet<String>);
    let mut counts: BTreeMap<SuggestionKey, (usize, bool)> = BTreeMap::new();
    let mut pattern_counts: BTreeMap<SuggestionKey, PatternStats> = BTreeMap::new();
    for ap in s.inbox.approvals().iter().filter(|a| a.person == person_id) {
        if matches!(ap.risk.as_deref(), Some("financial" | "payment")) {
            continue;
        }
        let reversible = ap.risk.as_deref() == Some("reversible_write");
        let Some((connector, _)) = ap.tool.split_once("__") else { continue };
        for d in ap.destinations.as_deref().unwrap_or(&[]) {
            let norm = normalized(d);
            if norm.is_empty() {
                continue;
            }
            if !is_covered(connector, &ap.tool, reversible, &norm) {
                let entry = counts.entry((connector.to_string(), ap.tool.clone(), norm.clone())).or_insert((0, true));
                entry.0 += 1;
                entry.1 = entry.1 && reversible;
            }
            if let Some(pat) = crate::rule_patterns::shared_narrow_pattern(std::slice::from_ref(&norm)) {
                let pat_str = pat.canonical();
                if !existing.iter().any(|r| {
                    r.compiled.as_ref().is_some_and(|c| {
                        c.connector == connector && (c.tool == ap.tool || (reversible && c.tool == REVERSIBLE_TOOLS_WILDCARD)) && c.destinations.contains(&pat_str)
                    })
                }) {
                    let pe = pattern_counts.entry((connector.to_string(), ap.tool.clone(), pat_str)).or_insert_with(|| (0, true, BTreeSet::new()));
                    pe.0 += 1;
                    pe.1 = pe.1 && reversible;
                    pe.2.insert(norm);
                }
            }
        }
    }
    let mut out: Vec<((String, String, String), usize)> = counts
        .into_iter()
        .filter_map(|(k, (n, rev))| {
            let min = if rev { TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS } else { TRUST_GRADUATION_MIN_APPROVALS };
            (n >= min).then_some((k, n))
        })
        .collect();
    for (k, (n, rev, distinct)) in pattern_counts {
        let min = if rev { TRUST_GRADUATION_MIN_REVERSIBLE_APPROVALS } else { TRUST_GRADUATION_MIN_APPROVALS };
        if distinct.len() >= 2 && n >= min {
            out.push((k, n));
        }
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    out.into_iter()
        .take(8)
        .map(|((connector, tool, destination), count)| {
            let words = format!("Allow {tool} to {destination} (approved {count} times)");
            json!({ "connector": connector, "tool": tool, "destination": destination, "count": count, "words": words })
        })
        .collect()
}

/// Suggest graduating repeated identical non-financial approvals into a standing allow rule.
async fn suggestions(State(k): State<Arc<Kernel>>, Caller(p): Caller) -> Response {
    let items = k.read(|s| suggestions_for(s, &p.id));
    Json(json!({ "suggestions": items })).into_response()
}

/// Words alone are recorded with nothing compiled, and so cover nothing.
async fn add(State(k): State<Arc<Kernel>>, Caller(p): Caller, Json(b): Json<NewRule>) -> Response {
    let (words, compiled) = match b.parts(&p.id) {
        Ok(x) => x,
        Err(m) => return err(StatusCode::BAD_REQUEST, m),
    };
    let id = crate::kernel::new_id("rule");
    let actor = format!("person:{}", p.id);
    let mut evs = vec![(actor.as_str(), Ev::Rule(Change::Proposed { id: id.clone(), person: p.id.clone(), compiled, words }))];
    if !b.proposed {
        evs.push((actor.as_str(), Ev::Rule(Change::Accepted { id: id.clone() })));
    }
    match k.emit_all(evs).await {
        Ok(_) => Json(json!({ "id": id })).into_response(),
        Err(e) => internal(e),
    }
}

async fn change(k: Arc<Kernel>, p: crate::config::Person, id: String, make: impl FnOnce(String) -> Change) -> Response {
    if !k.read(|s| s.rules.get(&id).is_some_and(|r| r.person == p.id)) {
        return err(StatusCode::NOT_FOUND, "no such rule");
    }
    match k.emit(&format!("person:{}", p.id), Ev::Rule(make(id.clone()))).await {
        Ok(_) => Json(json!({ "id": id })).into_response(),
        Err(e) => internal(e),
    }
}

/// The person rewrites their rule: new words, a new match, or both.
async fn edit(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>, Json(b): Json<NewRule>) -> Response {
    let person = p.id.clone();
    let (words, compiled) = match b.parts(&person) {
        Ok(x) => x,
        Err(m) => return err(StatusCode::BAD_REQUEST, m),
    };
    change(k, p, id, |id| Change::Edited { id, person, compiled, words }).await
}

async fn accept(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>) -> Response {
    change(k, p, id, |id| Change::Accepted { id }).await
}

async fn remove(State(k): State<Arc<Kernel>>, Caller(p): Caller, Path(id): Path<String>) -> Response {
    change(k, p, id, |id| Change::Removed { id }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Audience, Risk};

    fn person(id: &str) -> crate::config::Person {
        serde_json::from_value(json!({ "id": id, "groups": [] })).unwrap()
    }

    fn facts<'a>(name: &'a str, app: &'a str) -> ToolFacts<'a> {
        ToolFacts { name, app, risk: Risk::Irreversible, audience: Audience::Public }
    }

    #[test]
    fn a_rule_matches_only_its_person_connector_tool_and_destination() {
        let c = compile("alice", "drafts", "drafts__send", &["Bob <bob@corp.example>".to_string()], true, Effect::Allow).unwrap();
        assert_eq!(c.destinations, vec!["bob@corp.example".to_string()]);
        let alice = person("alice");
        assert!(policy::rule_covers(&c.cedar, &alice, &facts("drafts__send", "drafts"), "bob@corp.example").unwrap());
        assert!(!policy::rule_covers(&c.cedar, &alice, &facts("drafts__send", "drafts"), "eve@evil.example").unwrap());
        assert!(!policy::rule_covers(&c.cedar, &alice, &facts("drafts__wipe", "drafts"), "bob@corp.example").unwrap());
        assert!(!policy::rule_covers(&c.cedar, &person("bob"), &facts("drafts__send", "drafts"), "bob@corp.example").unwrap());
    }

    #[test]
    fn a_quote_in_a_destination_cannot_widen_the_rule() {
        let c = compile("alice", "drafts", "drafts__send", &["x\" || true || \"".to_string()], false, Effect::Allow).unwrap();
        assert!(!policy::rule_covers(&c.cedar, &person("alice"), &facts("drafts__send", "drafts"), "eve@evil.example").unwrap());
    }

    /// Allow stays narrow: one tool, and an allow naming no destination is
    /// kept with none, so it covers only actions that reach none
    /// (`allow_covers`). Ask and block may cover a whole connector.
    #[test]
    fn only_ask_and_block_may_be_as_wide_as_a_connector() {
        assert!(compile("alice", "slack", "", &[], false, Effect::Allow).is_err(), "an allow covered a whole connector");
        assert!(compile("alice", "slack", "slack__post", &[], false, Effect::Allow).is_ok_and(|c| c.destinations.is_empty()), "a tool's own allow was refused");
        let alice = person("alice");
        let block = compile("alice", "slack", "", &[], false, Effect::Block).unwrap();
        assert!(policy::rule_covers(&block.cedar, &alice, &facts("slack__post", "slack"), "").unwrap());
        assert!(policy::rule_covers(&block.cedar, &alice, &facts("slack__delete", "slack"), "#general").unwrap());
        assert!(!policy::rule_covers(&block.cedar, &alice, &facts("gmail__send", "gmail"), "").unwrap(), "a block reached another connector");
        assert!(!policy::rule_covers(&block.cedar, &person("bob"), &facts("slack__post", "slack"), "").unwrap(), "a block reached another person");
        let ask = compile("alice", "gmail", "gmail__send", &["Eve <eve@rival.example>".to_string()], true, Effect::Ask).unwrap();
        assert!(!ask.once, "only an allow is spent");
        assert!(policy::rule_covers(&ask.cedar, &alice, &facts("gmail__send", "gmail"), "eve@rival.example").unwrap());
        assert!(!policy::rule_covers(&ask.cedar, &alice, &facts("gmail__send", "gmail"), "bob@corp.example").unwrap());
    }

    /// A rule written before effects existed reads as an allow, and its
    /// words are content the log may have lost.
    #[test]
    fn an_old_rule_reads_as_an_allow_with_no_words() {
        let old = json!({ "change": "proposed", "id": "r", "person": "alice",
            "compiled": { "connector": "d", "tool": "d__s", "destinations": ["b@c.example"], "once": false, "cedar": "permit(principal, action, resource);" } });
        let mut l = Ledger::default();
        l.apply(&serde_json::from_value(old).unwrap());
        let r = &l.of("alice")[0];
        assert_eq!((r.effect(), r.words.clone()), (Effect::Allow, None));
    }

    #[test]
    fn an_edit_changes_the_match_and_keeps_the_acceptance() {
        let mut l = Ledger::default();
        let allow = compile("alice", "d", "d__s", &["b@c.example".to_string()], false, Effect::Allow).unwrap();
        l.apply(&Change::Proposed { id: "r".into(), person: "alice".into(), compiled: Some(allow), words: Some("let it mail Bob".into()) });
        l.apply(&Change::Accepted { id: "r".into() });
        let block = compile("alice", "d", "", &[], false, Effect::Block).unwrap();
        l.apply(&Change::Edited { id: "r".into(), person: "alice".into(), compiled: Some(block), words: Some("never use d".into()) });
        let r = &l.of("alice")[0];
        assert!(r.accepted && r.live());
        assert_eq!((r.effect(), r.words.as_deref()), (Effect::Block, Some("never use d")));
    }

    #[test]
    fn an_unaccepted_or_spent_rule_is_not_live() {
        let compiled = compile("alice", "d", "d__s", &["b@c.example".to_string()], true, Effect::Allow).unwrap();
        let mut l = Ledger::default();
        l.apply(&Change::Proposed { id: "r".into(), person: "alice".into(), compiled: Some(compiled), words: None });
        assert!(!l.of("alice")[0].live(), "a proposal covered something");
        l.apply(&Change::Accepted { id: "r".into() });
        assert!(l.of("alice")[0].live());
        l.apply(&Change::Used { id: "r".into(), run: "x".into(), call_id: "y".into() });
        assert!(!l.of("alice")[0].live(), "a once rule ran twice");
        l.apply(&Change::Proposed { id: "w".into(), person: "alice".into(), compiled: None, words: Some("be careful".into()) });
        l.apply(&Change::Accepted { id: "w".into() });
        assert!(!l.of("alice")[1].live(), "words alone covered something");
    }

    #[test]
    fn a_short_value_is_not_treated_as_a_credential() {
        assert!(!discloses("a test of the word", "test"));
        assert!(discloses("key=sk-long-secret-value", "sk-long-secret-value"));
        assert!(secret_values(r#"{"access_token":"tok-abc","expires_at":1}"#).contains(&"tok-abc".to_string()));
    }

    #[test]
    fn domain_wildcard_rule_matches_only_that_domain() {
        let c = compile("alice", "gmail", "gmail__send", &["@acme.example".to_string()], false, Effect::Allow).unwrap();
        let alice = person("alice");
        assert!(policy::rule_covers(&c.cedar, &alice, &facts("gmail__send", "gmail"), "bob@acme.example").unwrap());
        assert!(policy::rule_covers(&c.cedar, &alice, &facts("gmail__send", "gmail"), "carol@acme.example").unwrap());
        assert!(!policy::rule_covers(&c.cedar, &alice, &facts("gmail__send", "gmail"), "bob@evil-acme.example").unwrap());
        assert!(!policy::rule_covers(&c.cedar, &alice, &facts("gmail__send", "gmail"), "bob@acme.example.evil.org").unwrap());
    }

    #[test]
    fn reversible_tool_group_and_prefix_wildcards_stay_bounded() {
        let c = compile("alice", "github", REVERSIBLE_TOOLS_WILDCARD, &["atonorobotics/*".to_string(), "*.acme.example".to_string()], false, Effect::Allow).unwrap();
        let alice = person("alice");
        let rev = ToolFacts { name: "github__update_issue", app: "github", risk: Risk::ReversibleWrite, audience: Audience::Internal };
        let irrev = ToolFacts { name: "github__delete_repo", app: "github", risk: Risk::Irreversible, audience: Audience::Internal };
        let fin = ToolFacts { name: "github__sponsor", app: "github", risk: Risk::Financial, audience: Audience::Public };
        assert!(allow_covers(&c, &alice, &rev, &["atonorobotics/magnus-teams".to_string()]));
        assert!(allow_covers(&c, &alice, &rev, &["api.acme.example".to_string()]));
        assert!(!allow_covers(&c, &alice, &rev, &["otherorg/repo".to_string()]));
        assert!(!allow_covers(&c, &alice, &irrev, &["atonorobotics/magnus-teams".to_string()]));
        assert!(!allow_covers(&c, &alice, &fin, &["atonorobotics/magnus-teams".to_string()]));
    }

    #[test]
    fn public_domains_blocked_on_allow_and_smuggling_rejected_by_cedar_and_matcher() {
        assert!(compile("alice", "gmail", "gmail__send", &["@gmail.com".into()], false, Effect::Allow).is_err());
        assert!(compile("alice", "web", "web_fetch", &["*.amazonaws.com".into()], false, Effect::Allow).is_err());
        assert!(compile("alice", "gmail", "", &["@gmail.com".into()], false, Effect::Ask).is_ok());
        assert!(compile("alice", "web", "", &["*.amazonaws.com".into()], false, Effect::Block).is_ok());

        let alice = person("alice");
        let c_mail = compile("alice", "gmail", "gmail__send", &["@acme.example".into()], false, Effect::Allow).unwrap();
        let f_mail = facts("gmail__send", "gmail");
        assert!(!policy::rule_covers(&c_mail.cedar, &alice, &f_mail, "a@evil.com@acme.example").unwrap());
        assert!(!allow_covers(&c_mail, &alice, &f_mail, &["a@evil.com@acme.example".into()]));

        let c_host = compile("alice", "web", "web_fetch", &["*.acme.example".into()], false, Effect::Allow).unwrap();
        let f_web = ToolFacts { name: "web_fetch", app: "web", risk: Risk::Read, audience: Audience::Public };
        assert!(!policy::rule_covers(&c_host.cedar, &alice, &f_web, "user@api.acme.example").unwrap());
        assert!(!allow_covers(&c_host, &alice, &f_web, &["user@api.acme.example".into()]));

        let c_git = compile("alice", "github", "github__update_issue", &["atonorobotics/*".into()], false, Effect::Allow).unwrap();
        let f_git = ToolFacts { name: "github__update_issue", app: "github", risk: Risk::ReversibleWrite, audience: Audience::Internal };
        for bad_path in ["atonorobotics/../other", "atonorobotics/a/b"] {
            assert!(!policy::rule_covers(&c_git.cedar, &alice, &f_git, bad_path).unwrap(), "Cedar allowed {bad_path}");
            assert!(!allow_covers(&c_git, &alice, &f_git, &[bad_path.into()]), "allow_covers allowed {bad_path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn suggestions_graduate_distinct_corporate_recipients_and_skip_public_mail() {
        let s = crate::admin_app::tests::server_with("", |_| axum::Router::new()).await;
        for (idx, dest) in ["a@acme.example", "b@acme.example", "c@acme.example", "a@gmail.com", "b@gmail.com", "c@gmail.com"].into_iter().enumerate() {
            s.k.emit(
                "person:mo",
                Ev::Approval(crate::events::ApprovalPayload {
                    id: format!("ap_{idx}"),
                    item: format!("it_{idx}"),
                    person: "mo".into(),
                    task: "t1".into(),
                    tool: "gmail__send".into(),
                    input_hash: None,
                    scope: "once".into(),
                    until: None,
                    reason: None,
                    risk: Some("irreversible".into()),
                    destinations: Some(vec![dest.into()]),
                }),
            )
            .await
            .unwrap();
        }
        let suggs = s.k.read(|st| suggestions_for(st, "mo"));
        assert!(suggs.iter().any(|x| x["destination"] == "@acme.example"), "expected @acme.example graduation suggestion: {suggs:?}");
        assert!(!suggs.iter().any(|x| x["destination"] == "@gmail.com"), "public domain @gmail.com must never be suggested: {suggs:?}");
        s.done().await;
    }
}
