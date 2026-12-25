//! Off-path connector tool catalog refresh (Revision 2 §1).
//!
//! Keeps interactive turns fast by serving fresh or versioned cached/pinned
//! catalogs immediately while refreshing stale connector `tools/list` entries
//! and screening changed definitions in deduplicated background tasks driven
//! from `Kernel::sweep`.

use super::agent_loop;
use crate::apps::AppTool;
use crate::config::Connector;
use crate::connectors::AccountRef;
use crate::kernel::Kernel;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bounded timeout (seconds) for an initial cold-start `tools/list` fetch when
/// no cached list and no versioned pins exist yet for a newly connected app.
const INITIAL_TOOL_FETCH_TIMEOUT_SECS: u64 = 5;

impl Kernel {
    /// Enqueue an asynchronous catalog refresh for `(connector, account)` and
    /// wake the sweep loop so stale tool lists refresh off the interactive path.
    pub(super) fn enqueue_tool_refresh(&self, connector: &str, account: &AccountRef) {
        let key = account.name(connector);
        let mut pending = self.pending_tool_refreshes.lock().unwrap_or_else(|e| e.into_inner());
        pending.insert(key, (connector.to_string(), account.clone()));
        drop(pending);
        self.due_notify.notify_one();
    }

    /// Return the live/cached tool list for `(c, account)` without stalling an
    /// interactive turn on a stale refresh:
    /// - Fresh cache -> returned immediately.
    /// - Stale cache -> returned immediately AND queued for background refresh.
    /// - Cold start with existing screened pins -> returns `None` (caller serves
    ///   versioned pins immediately) AND queued for background refresh.
    /// - Cold start with zero pins (brand-new connection) -> one bounded initial fetch.
    pub(super) async fn app_tools_for_turn(&self, c: &Connector, owner: &str, account: &AccountRef) -> Option<Vec<AppTool>> {
        let key = account.name(&c.name);
        {
            let cache = self.live_tools.lock().await;
            if let Some((at, tools)) = cache.get(&key) {
                let tools = tools.clone();
                let stale = at.elapsed() >= agent_loop::LIVE_TOOLS_FRESH;
                drop(cache);
                if stale {
                    self.enqueue_tool_refresh(&c.name, account);
                }
                return Some(tools);
            }
        }
        // If versioned screened pins already exist for this connector, serve them
        // immediately and refresh asynchronously off the interactive path.
        let has_pins = c.tools.keys().any(|remote| self.usable_pin(&format!("{}__{remote}", c.name), owner).is_ok());
        if has_pins {
            self.enqueue_tool_refresh(&c.name, account);
            return None;
        }
        // Cold start with zero pinned tools: perform one bounded initial fetch.
        match tokio::time::timeout(Duration::from_secs(INITIAL_TOOL_FETCH_TIMEOUT_SECS), self.fetch_and_cache_app_tools(c, account)).await {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!("initial list tools of {} timed out after {INITIAL_TOOL_FETCH_TIMEOUT_SECS}s; continuing asynchronously", c.name);
                self.enqueue_tool_refresh(&c.name, account);
                None
            }
        }
    }

    /// Fetch `tools/list` for `(c, account)`, update `live_tools` / `refused_apps`,
    /// and record any newly added tools or screen changed definitions.
    pub(crate) async fn fetch_and_cache_app_tools(&self, c: &Connector, account: &AccountRef) -> Option<Vec<AppTool>> {
        let key = account.name(&c.name);
        let secret = self.connector_secret(c, account).await.ok().flatten();
        if c.credential.is_some() && secret.is_none() {
            return None;
        }
        match self.app_tools(c, secret.as_ref().map(|s| s.expose())).await {
            Ok(t) => {
                self.refused_apps.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                self.live_tools.lock().await.insert(key, (Instant::now(), t.clone()));
                Some(t)
            }
            Err(e) => {
                tracing::warn!("list tools of {}: {e:#}", c.name);
                if let Some(r) = crate::apps::refusal(&format!("{e:#}")) {
                    self.refused_apps.lock().unwrap_or_else(|e| e.into_inner()).insert(key, r);
                }
                None
            }
        }
    }

    /// Refresh stale and queued connector tool catalogs in deduplicated background
    /// tasks from `Kernel::sweep`, screening any changed tool descriptions off the
    /// interactive path.
    pub(crate) async fn refresh_stale_tool_catalogs(self: &Arc<Self>) {
        let mut targets: Vec<(String, AccountRef)> = {
            let mut pending = self.pending_tool_refreshes.lock().unwrap_or_else(|e| e.into_inner());
            pending.drain().map(|(_, v)| v).collect()
        };
        // Also scan cached entries whose freshness TTL has expired so background
        // catalog updates and description screens complete before the next user turn.
        let stale_keys: Vec<String> = {
            let cache = self.live_tools.lock().await;
            cache.iter().filter(|(_, (at, _))| at.elapsed() >= agent_loop::LIVE_TOOLS_FRESH).map(|(k, _)| k.clone()).collect()
        };
        if !stale_keys.is_empty() {
            let connectors = self.connectors();
            let people = self.people().ids();
            for c in &connectors {
                for person in &people {
                    if !self.connected(c, person) || self.lapsed(c, person) {
                        continue;
                    }
                    let account = self.listing_account(c, person);
                    let key = account.name(&c.name);
                    if stale_keys.iter().any(|k| k == &key) && !targets.iter().any(|(cn, a)| cn == &c.name && a == &account) {
                        targets.push((c.name.clone(), account));
                    }
                }
            }
        }
        for (conn_name, account) in targets {
            let key = account.name(&conn_name);
            {
                let mut active = self.refreshing_tools.lock().unwrap_or_else(|e| e.into_inner());
                if !active.insert(key.clone()) {
                    continue;
                }
            }
            let Some(c) = self.connector(&conn_name) else {
                self.refreshing_tools.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                continue;
            };
            let k = self.clone();
            tokio::spawn(async move {
                if let Some(live) = k.fetch_and_cache_app_tools(&c, &account).await {
                    if let Err(e) = k.tools_added(&c, &live).await {
                        tracing::warn!("background tools_added for {}: {e:#}", c.name);
                    }
                    for remote in c.tools.keys() {
                        if let Some(t) = live.iter().find(|t| &t.name == remote) {
                            let full = format!("{}__{remote}", c.name);
                            if let Err(e) = k.pin(&c, &full, t, None).await {
                                tracing::warn!("background screen {full}: {e:#}");
                            }
                        }
                    }
                }
                k.refreshing_tools.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            });
        }
    }
}
