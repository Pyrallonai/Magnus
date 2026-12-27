//! Tools found on demand (`find_tools`): a person's connected apps past
//! `tools::LOAD_ALL`, and the built-ins that drive a browser or a computer.
//!
//! Every model call carries the definitions of every tool it is offered.
//! The browser's and the computer's are 27 tools in production's set-up,
//! about 10 KB in every call, though most work never opens either.
//!
//! The tool list comes first in the prompt, so any change to it makes the
//! provider read the whole prompt again uncached. Found tools were added to
//! it from the next call: in production that was 30% of all uncached input,
//! and starting runs with the 40 tools their person found most did not
//! help, since one person's runs found 311 different tools in a week. So a
//! run's tool list never changes for what it finds: `find_tools` answers
//! with the full definitions, which the transcript keeps after the cached
//! prefix, and the model calls a found tool through `use_tool`
//! (`tool_registry::Call`). The boundary judges the named tool, as for any call.

use super::*;
use crate::tool_registry::{actions, decl, Need, Offer};

/// The sandbox's tools ordinary work uses: delivering a file and reading an
/// attachment. They stay offered.
const ALWAYS_OFFERED: &[&str] = &["deliver_file", "open_attachment", "import_attachment"];
/// The most app tools one search answers with.
const MAX_APP_HITS: usize = 8;
/// The most a search's answer holds of definitions, in bytes, so that it is
/// read whole (`MAX_RESULT_IN_CONTEXT`): a group's tools first, then app
/// tools best first while they fit. Something found is always given.
const MAX_FOUND_BYTES: usize = 14_000;

/// The group an on-demand built-in loads with, if it is one: an action's
/// tool loads with the tool of several actions it is one of (`browser`, a
/// signed-in identity's actions too, or `computer`), so that tool's
/// definition is always found whole; the computer's other tools (its
/// sandbox and its shell) load with `computer`.
pub(crate) fn group(name: &str) -> Option<&'static str> {
    if ALWAYS_OFFERED.contains(&name) {
        return None;
    }
    if let Some(m) = actions::merged_of(name) {
        return m.all_actions().any(on_demand).then_some(m.name);
    }
    on_demand(name).then_some(COMPUTER)
}

/// The group of the computer's tools that are no action of a tool.
const COMPUTER: &str = "computer";

/// Whether a built-in is offered only once found: it needs a browser, a
/// sandbox or the person's computer.
fn on_demand(name: &str) -> bool {
    decl(name).is_some_and(|d| matches!(d.offer, Offer::Run(Need::Browser | Need::Sandbox | Need::Computer | Need::Screen)))
}

fn words_of(query: &str) -> Vec<String> {
    query.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 2).map(String::from).collect()
}

/// Built-in group explicitly named by a query word, if any.
fn named_group(word: &str) -> Option<&'static str> {
    match word {
        "browser" | "webpage" | "website" => Some("browser"),
        "computer" | "sandbox" | "desktop" | "shell" | "terminal" => Some("computer"),
        _ => None,
    }
}

/// How many of `words` the tool's name or description holds.
fn score(words: &[String], t: &ToolSpec) -> usize {
    let hay = format!("{} {}", t.name.replace('_', " "), t.description).to_lowercase();
    words.iter().filter(|w| hay.contains(w.as_str())).count()
}

/// Of `builtins`, every tool of each group a search of `words` finds: one
/// it names, or one with a tool that matches as well as `best`.
fn groups_found(words: &[String], best: usize, builtins: Vec<ToolSpec>) -> Vec<ToolSpec> {
    let builtins: Vec<ToolSpec> = builtins.into_iter().filter(|t| group(&t.name).is_some()).collect();
    let mut groups: std::collections::BTreeSet<&str> = builtins.iter().filter(|t| score(words, t) >= best).filter_map(|t| group(&t.name)).collect();
    for g in words.iter().filter_map(|w| named_group(w)) {
        if builtins.iter().any(|t| group(&t.name) == Some(g)) {
            groups.insert(g);
        }
    }
    builtins.into_iter().filter(|t| group(&t.name).is_some_and(|g| groups.contains(g))).collect()
}

impl Kernel {
    /// The built-ins this server can carry out.
    pub(super) fn server_builtins(&self) -> Vec<ToolSpec> {
        tools::builtin_specs(self.sandboxes.available(), self.web.can_search(), self.browser.available() || self.cfg.computer.is_some(), self.cfg.computer.is_some())
    }

    /// Of `specs`, every tool a call is offered: past `LOAD_ALL` app tools
    /// none, and no on-demand built-in, with `find_tools` and `use_tool`
    /// while anything is left to find; for a sub-agent, those its parent
    /// named too. `every` is all of them. What a run finds never changes it.
    pub(super) fn with_found(&self, run: &Run, mut specs: Vec<ToolSpec>, apps: Vec<ToolSpec>, every: bool) -> Vec<ToolSpec> {
        if every {
            specs.extend(apps);
            return specs;
        }
        let named: std::collections::BTreeSet<String> = self.read(|s| s.sub_agents.get(&run.id).map(|sa| sa.tools.iter().cloned().collect()).unwrap_or_default());
        let offered = specs.len();
        let given = |t: &str| named.contains(t) || actions::merged_of(t).is_some_and(|m| named.contains(m.name));
        specs.retain(|t| group(&t.name).is_none() || given(&t.name));
        let mut finding = specs.len() < offered;
        if apps.len() > tools::LOAD_ALL {
            specs.extend(apps.into_iter().filter(|t| named.contains(&t.name)));
            finding = true;
        } else {
            specs.extend(apps);
        }
        if finding {
            specs.extend(tools::finding_specs());
        }
        specs
    }

    /// `find_tools`: filter authorized tools first, rank deterministically,
    /// page all authorized matches via `cursor`, and reuse schema revisions
    /// (`schema_rev`) already delivered earlier in the run or passed in
    /// `known_revs` (Revision 2 §1).
    pub(crate) async fn find_tools_paged(&self, run: &Run, query: &str, cursor: usize, known_revs: &std::collections::HashMap<String, String>) -> Value {
        let words = words_of(query);
        // Filter authorized tools first before ranking and paging so unauthorized
        // candidates never crowd out authorized matches (Revision 2 §1).
        let authorized_apps = self.admitted(run, self.app_tool_specs(run).await);
        let mut hits: Vec<(usize, ToolSpec)> = authorized_apps.into_iter().map(|t| (score(&words, &t), t)).filter(|(n, _)| *n > 0).collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let best = hits.first().map(|h| h.0).unwrap_or(1);

        let mut candidates: Vec<ToolSpec> = actions::merge(self.admitted(run, groups_found(&words, best, self.server_builtins())));
        let mut seen: std::collections::HashSet<String> = candidates.iter().map(|t| t.name.clone()).collect();
        for (_, t) in hits {
            if seen.insert(t.name.clone()) {
                candidates.push(t);
            }
        }
        let total = candidates.len();
        if total == 0 {
            return json!({ "tools": [], "total": 0, "cursor": 0, "next_cursor": Value::Null, "has_more": false, "note": "No tool matches. Try other words, or find_apps for an app the person has not connected." });
        }

        // Collect schema revisions from non-compacted replies in chronological
        // order (latest wins) plus explicit `known_revs`. Compacted `find_tools`
        // results are NOT treated as already in context so schemas are re-sent.
        let mut delivered: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let reply_bytes: Vec<usize> =
            run.replies.iter().map(|r| r.calls().iter().filter_map(|c| run.results.get(&c.id)).map(|res| res.text.len().min(MAX_RESULT_IN_CONTEXT)).sum()).collect();
        let compacted = compaction::compacted_before(&reply_bytes);
        for (i, reply) in run.replies.iter().enumerate() {
            for c in reply.calls() {
                if let Some(res) = run.results.get(&c.id) {
                    if i < compacted && res.text.len() > compaction::COMPACTED_RESULT_BYTES {
                        continue;
                    }
                    if let Some(arr) = res.data.as_ref().and_then(|d| d.get("tools")).and_then(Value::as_array) {
                        for entry in arr {
                            if entry.get("input_schema").is_some() {
                                if let (Some(name), Some(rev)) = (entry.get("name").and_then(Value::as_str), entry.get("schema_rev").and_then(Value::as_str)) {
                                    delivered.insert(name.to_string(), rev.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        for (k, v) in known_revs {
            delivered.insert(k.clone(), v.clone());
        }

        let offset = cursor.min(total);
        let mut page_entries: Vec<Value> = Vec::new();
        let mut bytes: usize = 0;
        let mut end = offset;
        for t in candidates.iter().skip(offset) {
            if page_entries.len() >= MAX_APP_HITS {
                break;
            }
            let rev = schema_rev(t);
            let entry = if delivered.get(&t.name).is_some_and(|known| known == &rev) {
                json!({ "name": t.name, "schema_rev": rev, "schema_unchanged": true })
            } else {
                json!({ "name": t.name, "schema_rev": rev, "description": t.description, "input_schema": t.input_schema })
            };
            let entry_bytes = entry.to_string().len();
            if !page_entries.is_empty() && bytes + entry_bytes > MAX_FOUND_BYTES {
                break;
            }
            bytes += entry_bytes;
            page_entries.push(entry);
            end += 1;
        }
        let has_more = end < total;
        json!({
            "tools": page_entries,
            "total": total,
            "cursor": offset,
            "next_cursor": has_more.then_some(end),
            "has_more": has_more,
        })
    }
}

/// Deterministic 12-hex-char revision digest of a tool's description and input schema.
pub(crate) fn schema_rev(t: &ToolSpec) -> String {
    use sha2::{Digest, Sha256};
    let raw = serde_json::to_string(&(&t.description, &t.input_schema)).unwrap_or_default();
    let hex = hex::encode(Sha256::digest(raw.as_bytes()));
    hex[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browser_and_computer_tools_are_on_demand_and_delivery_is_not() {
        assert_eq!(group("browser_navigate"), Some("browser"));
        assert_eq!(group("computer_exec"), Some("computer"));
        assert_eq!(group("sandbox_exec"), Some("computer"));
        for t in ALWAYS_OFFERED.iter().chain(&["task_complete", "find_tools", "memory_search"]) {
            assert_eq!(group(t), None, "{t} is on demand");
        }
        for t in ALWAYS_OFFERED {
            assert!(decl(t).is_some(), "{t} is no tool");
        }
    }

    /// The on-demand groups are what made every call carry them: a run's
    /// default offer, with everything the server has, is that much smaller.
    #[test]
    fn the_groups_hold_most_of_the_servers_own_tools() {
        let all = tools::builtin_specs(true, true, true, true);
        let bytes = |v: &[&ToolSpec]| v.iter().map(|t| serde_json::to_string(t).map(|s| s.len()).unwrap_or(0)).sum::<usize>();
        let on_demand: Vec<&ToolSpec> = all.iter().filter(|t| group(&t.name).is_some()).collect();
        assert!(on_demand.len() >= 25, "{} on demand", on_demand.len());
        assert!(bytes(&on_demand) > 8_000, "{} bytes on demand", bytes(&on_demand));
    }

    /// The signed-in identity's browser actions loaded with the computer,
    /// so a search for "browser" found the browser without them, and one
    /// for "computer" a browser of identity actions alone. A tool of
    /// several actions is found whole, or not at all.
    #[test]
    fn a_tool_of_several_actions_is_found_whole() {
        let all = tools::builtin_specs(true, true, true, true);
        let whole = |name: &str| actions::merge(all.clone()).into_iter().find(|t| t.name == name).unwrap_or_else(|| panic!("no {name}"));
        for query in ["browser", "computer", "sign in to the website", "click", "type into the page", "take a screenshot"] {
            let found = actions::merge(groups_found(&words_of(query), 1, all.clone()));
            for m in actions::MERGED {
                if let Some(t) = found.iter().find(|t| t.name == m.name) {
                    assert_eq!(t.input_schema, whole(m.name).input_schema, "{query:?} found {} without all its actions", m.name);
                }
            }
            for t in &found {
                assert!(actions::merged_of(&t.name).is_none(), "{query:?} found {} beside its tool", t.name);
            }
        }
        let browser = actions::merge(groups_found(&words_of("browser"), 1, all.clone()));
        let b = browser.iter().find(|t| t.name == "browser").map(|t| t.input_schema["properties"]["action"]["enum"].clone());
        assert_eq!(b, Some(json!(["navigate", "snapshot", "click", "type", "select", "scroll", "key", "back", "screenshot", "network_log", "downloads", "upload", "sign_in"])));
        assert_eq!(group("browser_as_click"), Some("browser"));
        assert_eq!(group("browser_sign_in"), Some("browser"));
        assert_eq!(group("computer_click"), Some("computer"));
    }

    #[test]
    fn words_and_named_groups_handle_short_and_mixed_queries() {
        assert_eq!(words_of("ui vm db a"), vec!["ui", "vm", "db"]);
        assert_eq!(named_group("browser"), Some("browser"));
        assert_eq!(named_group("sandbox"), Some("computer"));
        assert_eq!(named_group("computer"), Some("computer"));
        assert_eq!(named_group("gmail"), None);
    }

    #[tokio::test]
    async fn find_tools_paged_supports_cursor_and_reuses_schema_revisions_and_read_result_reopens_ranges() {
        let tools: Vec<crate::apps::AppTool> = (0..10)
            .map(|i| crate::apps::AppTool {
                name: format!("invoice_action_{i:02}"),
                description: format!("Manage invoice item {i}"),
                input_schema: json!({ "type": "object", "properties": { "id": { "type": "string" } } }),
                annotations: json!({}),
            })
            .collect();
        let fake = crate::transport::fake::Fake { tools, ..crate::transport::fake::Fake::new(crate::transport::Kind::Brokered) };
        let (url, _fake) = fake.install();
        let mut app_cfg = format!("[[connectors]]\nname = \"erp\"\nurl = \"{url}\"\naudience = \"private\"\nlabel = \"untrusted+private\"\n");
        for i in 0..10 {
            app_cfg.push_str(&format!("[connectors.tools.invoice_action_{i:02}]\nrisk = \"read\"\n"));
        }
        let s = crate::admin_app::tests::server_with(&app_cfg, |_| axum::Router::new()).await;
        let run_id = "r_find_page".to_string();
        let cfg = json!({
            "adapter": "anthropic", "model": "m", "max_retries": 0, "max_tokens": 1024,
            "budget": { "max_usd": 5.0, "max_actions": 10, "max_model_calls": 10 },
            "verifier": false, "instructions": "test", "harness": "test"
        });
        let task_ev: crate::events::Ev = serde_json::from_value(json!({
            "kind": "task_created", "task": "t_fp", "run": run_id, "person": "mo", "text": "find", "config": cfg
        }))
        .unwrap();
        s.k.emit("person:mo", task_ev).await.unwrap();
        let run = s.k.read(|st| st.runs.get(&run_id).cloned()).unwrap();
        let page1 = s.k.find_tools_paged(&run, "invoice", 0, &std::collections::HashMap::new()).await;
        let tools1 = page1["tools"].as_array().unwrap();
        assert_eq!(page1["total"], 10);
        assert_eq!(tools1.len(), 8);
        assert_eq!(page1["has_more"], true);
        assert_eq!(page1["next_cursor"], 8);
        let first_name = tools1[0]["name"].as_str().unwrap().to_string();
        let first_rev = tools1[0]["schema_rev"].as_str().unwrap().to_string();
        assert!(tools1[0].get("input_schema").is_some(), "first delivery includes full schema");

        // Passing known_revs omits input_schema and marks schema_unchanged=true.
        let mut known = std::collections::HashMap::new();
        known.insert(first_name.clone(), first_rev.clone());
        let page_reused = s.k.find_tools_paged(&run, "invoice", 0, &known).await;
        let reused0 = &page_reused["tools"].as_array().unwrap()[0];
        assert_eq!(reused0["name"], first_name);
        assert_eq!(reused0["schema_unchanged"], true);
        assert!(reused0.get("input_schema").is_none(), "unchanged schema must not be resent");

        // Cursor at next_cursor=8 returns the remaining 2 authorized tools cleanly.
        let page2 = s.k.find_tools_paged(&run, "invoice", 8, &std::collections::HashMap::new()).await;
        assert_eq!(page2["cursor"], 8);
        assert_eq!(page2["has_more"], false);
        assert!(page2["next_cursor"].is_null());
        assert_eq!(page2["tools"].as_array().unwrap().len(), 2);
        assert_ne!(page2["tools"].as_array().unwrap()[0]["name"], first_name);

        // Op::ReadResult reopens any byte range of an earlier recorded tool result in the same run.
        let payload = format!("HEAD:{}", "xyz0123456".repeat(300));
        s.k.emit(
            "kernel",
            crate::events::Ev::ToolResult {
                run: run_id.clone(),
                call_id: "call_big".into(),
                key: Some("k_big".into()),
                status: "done".into(),
                text: payload.clone(),
                is_error: false,
                label: crate::tools::Label { untrusted: false, private: false },
                data: None,
                sources: vec![],
                check: false,
            },
        )
        .await
        .unwrap();
        let a = crate::boundary::Action {
            run: run_id.clone(),
            call_id: "c_rr".into(),
            step_id: "s_rr".into(),
            tool: "read_result".into(),
            input: json!({ "call_id": "call_big", "offset": 5, "limit": 20 }),
            issuer: crate::boundary::Issuer::Model,
        };
        let (out_text, is_err, meta) = s.k.core_tool(crate::tools_core::Op::ReadResult, &a, "k_rr").await.unwrap();
        assert!(!is_err);
        let parsed: Value = serde_json::from_str(&out_text).expect("read_result text must carry model-visible JSON metadata");
        assert_eq!(parsed["text"], &payload[5..25]);
        assert_eq!(parsed["offset"], 5);
        assert_eq!(parsed["end"], 25);
        assert_eq!(parsed["has_more"], true);
        assert_eq!(parsed["next_offset"], 25);
        assert_eq!(meta.unwrap()["has_more"], true);

        // Multi-byte UTF-8 tiny limit must still make forward progress.
        let (mb_slice, mb_start, mb_end, mb_more) = crate::run::compaction::slice_result("🚀hello", 0, 1);
        assert_eq!(mb_slice, "🚀");
        assert_eq!(mb_start, 0);
        assert_eq!(mb_end, 4);
        assert!(mb_more);
    }
}
