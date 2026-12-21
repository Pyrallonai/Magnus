# 2026-12-21 — Action-scoped security and browser reliability

## Choice
Replace sticky taint-based provenance gates with deterministic action-scoped checks, fix the computer egress proxy and browser VM wiring, upgrade the browser sidecar and snapshotter, and tighten agent autonomy prompts and auto-reasoning.

## Why
Magnus repeatedly stalled on everyday web and multi-step work for four structural reasons:

1. **Sticky taint and verbatim-URL provenance blocked legitimate browsing and replies.**
   - Opening pages, typing public search queries, clicking through sites inside an `OpenWeb` worker, or replying after reading thread history triggered false-positive refusals or approval cards even when no secret or private data left the system.
   - `page_acts.rs`, link-following-only `OpenWeb` restrictions, LLM-judged web-query budgets, and cross-thread untrusted-reply staging are replaced with deterministic `scrub_check` validation on URLs (`validate_web_url`) and public typed text (`validate_typed_text`), full `OPEN_WEB_TOOLS` (including `browser_type`, `browser_select`, `browser_scroll`, `browser_key`), and action-scoped destination checks in `boundary.rs` (public cookie-free `web`/`browser` tools and `Audience::Private` local/sandbox/connector writes do not trigger Case-3 `NEW_DESTINATION`, while signed-in identity browser writes such as `browser_as_*` acts and `browser_sign_in`, plus `Audience::Public` egress widening such as `add_computer_destination`, remain protected by the user envelope / Case-3).
   - Turn starts (`start.rs`) and clean recall (`tainted_recall.rs`) stop folding unrelated prior thread/playbook/commitment taint into new work. Bare hosts in user text are extracted while ignoring filenames (`envelope/resolve.rs`), and signed-in identity VMs resolve `Role::Identity { site }` (`web_reads.rs`).
   - `Compartment::OpenWeb.link_following_only` stays `#[serde(default)]` strictly for event replay compatibility and is ignored by `Ledger::refusal`.
   - The four invariant tests affected by this policy shift (`tests/invariants/tests/inv4_taint.rs` and `tests/invariants/tests/inv4_compartments.rs`) are updated with owner approval to verify deterministic secret blocking and action-scoped enforcement directly.

2. **Egress proxy and VM startup dropped real web traffic.**
   - `after_boot` (`computer/service.rs`) now trusts the egress CA before starting the desktop so browsers pick up the proxy certificate from launch.
   - `running_browser` (`computer/identity.rs`) reconciles VM state by emitting `Change::Started` when `computerd` reports `"running"`.
   - `computer/egress/framing.rs` adds proper HTTP response framing (skipping `1xx` interim responses such as `103 Early Hints`, preserving `101` WebSocket upgrades, supporting `Transfer-Encoding: chunked` requests, and keep-alive inside `CONNECT` tunnels).
   - `computer/egress/mod.rs` falls back across resolved upstream addresses (`connect_upstream`), `policy.rs` supports subdomain matching for `OpenPage` (`host_matches_page`), expands `MAX_LEARNED_HOSTS_PER_PAGE` to `96`, filters noisy hosts from asset learning, and `audit.rs` raises `EGRESS_AUDIT_POOL_SIZE` to `32` with post-response `result` rows logged asynchronously.
   - `run/mod.rs` passes `browser.available() || cfg.computer.is_some()` to `harness_text` so computer-backed deployments expose browser guidance consistently.

3. **Browser sidecar, jail, and `web_fetch` failed silently or dropped page content.**
   - `browser/sidecar.js` walks child frames (`f1_e1`...), open Shadow DOM, `display: contents` and zero-box wrappers, all visible semantic text tags, and nested interactive descendants; tracks popup/`target="_blank"` pages without letting `render_html` hijack `entry.page`; adds `scroll` and `key` actions (wired through `sandbox/guest/src/browser.rs`, `run_tools.rs`, `actions.rs`, and `tools.json`); uses a standard Chrome User-Agent, `--headless=new`, `--disable-blink-features=AutomationControlled`, and `navigator.webdriver` masking; and keeps up to 3 lines / 500 chars of error context.
   - `browser/jail.sh` mounts `/etc/ssl/certs`, `/etc/ca-certificates`, and `/etc/chromium` read-only (`--ro-bind-try`).
   - Host (`crates/magnus/src/browser.rs`) and guest (`sandbox/guest/src/browser.rs`) capture sidecar `stderr` instead of discarding it to `/dev/null`.
   - `crates/magnus/src/web.rs` sends a browser-compatible `User-Agent` and `Accept` header.

4. **Prompts, auto-reasoning, and recovery nudged the agent to give up early.**
   - `tools.json` removes the stale hand-back restriction from `browser_type` and fixes `computer` to reference `computer_exec`.
   - `agent.md` and `chat.md` state the `web_fetch` -> `browser`/`research_web` -> `computer` fallback ladder and limit `needs_you`/`handed_back` to credentials, payments, or owner decisions.
   - `run/auto_reasoning.rs` makes `medium` the default for tool/browsing/lookup tasks and bumps auto-chosen levels one step (`low` -> `medium`, `medium` -> `high`) after a context reset without overriding explicit user picks.
   - `run/lost.rs` drops the `task_fail` nudge on final context resets.
