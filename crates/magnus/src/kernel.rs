//! The kernel: wiring, the single writer, boot, and the sweeper that keeps
//! runs moving. Every change goes through `emit`: append to the log first,
//! then apply to the projection.

#[cfg(test)]
pub(crate) mod read_nesting;
mod types;
use crate::adapters::Adapters;
use crate::apps::{AppTool, Mcp};
use crate::config::Config;
use crate::events::Ev;
use crate::log::{Event, Log};
use crate::sandbox::Sandboxes;
use crate::state::{State, Status};
use crate::vault::Vault;
use crate::web::Web;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
pub use types::*;

/// How long startup waits for the log's database.
const LOG_WAIT_SECS: Duration = Duration::from_secs(15);
/// The sweep's minimum pause between active passes.
const SWEEP_TICK_MS: Duration = Duration::from_millis(500);
/// Bounded recovery scan ceiling when no due item or active run is scheduled sooner.
const MAX_SWEEP_RECOVERY_MS: Duration = Duration::from_secs(5);

pub const HARNESS_VERSION: &str = concat!("magnus-", env!("CARGO_PKG_VERSION"));

pub struct Kernel {
    pub cfg: Config,
    pub(crate) log: Arc<Log>,
    writer: crate::commit::Writer,
    /// Held while a person's decision is checked and recorded, so an inbox item or a chat card is decided once
    /// however many answers race in, and a change of roles keeps an owner however many race in.
    pub(crate) decide: DecideLocks,
    /// Held while a change to someone's account is checked and made, so two
    /// changes at once never leave the server without an enabled owner or
    /// admin (`Kernel::would_strand`).
    pub(crate) account_changes: tokio::sync::Mutex<()>,
    /// Held while a person's relationship notes are read and a new version written, so two changes at once never lose one.
    pub(crate) notes: tokio::sync::Mutex<()>,
    pub vault: Arc<Vault>,
    pub(crate) relay_keys: crate::connectors::relay::Keys, // This server's key with the relay, held once read.
    pub(crate) connecting: crate::connectors::Connecting,  // The apps' sign-ins in flight here.
    pub accounts: crate::accounts::Accounts,
    /// Computers paired with this server, and the certificates Cloudflare issued for them. Empty until device certificates are configured.
    pub devices: crate::devices::Devices,
    /// Sign-in through an identity provider, when one is configured.
    pub oidc: crate::admin_app::identity_provider::Slot,
    pub adapters: Adapters,
    pub mcp: Mcp,
    pub web: Web,
    pub sandboxes: Sandboxes,
    /// Brokered connectors' microVMs, one per person per connector.
    pub brokered: crate::brokered::Brokered,
    pub browser: crate::browser::Browser,
    drivers: Mutex<HashSet<String>>,
    pub(crate) leases: Mutex<HashMap<String, String>>,
    pub(crate) live_tools: tokio::sync::Mutex<HashMap<String, (Instant, Vec<AppTool>)>>,
    /// Each connection whose app refused Magnus when last asked for its tools, with its answer: said in the person's app index.
    pub(crate) refused_apps: Mutex<HashMap<String, String>>,
    /// The next free quarantine handle number of each quarantined tree, by its top run (`quarantine_runtime::reserve_handles`).
    pub(crate) handle_reservations: Mutex<HashMap<String, usize>>,
    pub live_text: Arc<Live>,
    /// What model calls in flight hold of every spend limit (`spend::holds`).
    pub(crate) spend_holds: crate::spend::holds::Holds,
    /// The knowledge base's search index.
    pub knowledge: crate::knowledge_index::Index,
    /// People's content, read for one person at a time (recall only).
    pub recall: crate::recall::Recall,
    /// Human-edited tool call inputs approved via edit-before-approving, keyed by `(run_id, call_id)`.
    pub(crate) approved_edits: Mutex<HashMap<(String, String), serde_json::Value>>,
    /// How long each log append took since boot, in microseconds (V6).
    pub capture: Mutex<Capture>,
    /// Compact invalidation frames pushed to `/v1/events` SSE subscribers.
    pub(crate) invalidations: tokio::sync::broadcast::Sender<crate::api::events_sse::Invalidation>,
    /// Per-person latest committed sequence number (`(global_seq, person_id -> seq)`) for `ETag` watermarks.
    person_seq: Mutex<(i64, HashMap<String, i64>)>,
    /// Pending human-edit observations for proposing style/preference facts on `#/you`.
    pub(crate) edits_teach: crate::onboarding::edits_teach::Tracker,
    /// The one-time links people made to connect a channel account.
    pub(crate) channel_links: crate::channels::Links,
    /// Slack events taken lately and installs on their way.
    pub(crate) slack: crate::channels::slack::Pending,
    /// Inbound Email-CC replay deduplication cache.
    pub(crate) email_cc: crate::channels::email_cc::Pending,
    /// Microsoft Teams JWKS, token cache, and replay deduplication state.
    pub(crate) msteams: crate::channels::msteams::Pending,
    /// WhatsApp Cloud API replay deduplication state.
    pub(crate) whatsapp: crate::channels::whatsapp::Pending,
    /// Per-IP sign-in, token, and password rate-limit windows.
    pub(crate) sign_in_limits: crate::api::sign_in::SignInLimits,
    /// Active SSE stream slots per-person and total.
    pub(crate) sse_slots: crate::api::events_sse::SseSlots,
    /// Per-Kernel push subscription reconciliation gate and rate throttle.
    pub(crate) push_subs_gate: crate::push_subs::PushSubsGate,
    /// Multi-tier model router and endpoint circuit breaker.
    pub(crate) router: crate::run::router::ModelRouter,
    /// Pooled virtual Xvfb display leases (:10..:25) held by active background runs.
    pub(crate) virtual_displays: crate::computer::virtual_display::VirtualDisplayPool,
    /// Opt-in per-computer takeover UI action recorder.
    pub(crate) workflow_recorder: crate::workflow::Recorder,
    /// Event-driven wakeup signal for `Kernel::sweep` when due work or attention items commit.
    pub(crate) due_notify: tokio::sync::Notify,
    /// Queued `(connector, account)` pairs awaiting background `tools/list` refresh, keyed by `account.name(connector)`.
    pub(crate) pending_tool_refreshes: Mutex<HashMap<String, (String, crate::connectors::AccountRef)>>,
    /// In-flight background `tools/list` refreshes keyed by `account.name(connector)`.
    pub(crate) refreshing_tools: Mutex<HashSet<String>>,
    /// Cached rebuildable ordered `DueIndex` keyed by `(state_seq, people_len, connectors_len, vault_rev)`.
    pub(crate) due_index_cache: Mutex<((i64, usize, usize, u64), crate::attention::DueIndex)>,
}

impl Kernel {
    pub async fn boot(cfg: Config) -> Result<Arc<Kernel>> {
        std::fs::create_dir_all(&cfg.server.state_dir)?;
        // The kernel before this one (a switch of releases, a restart, a
        // crash) may still be letting go of the log: Postgres frees its lock
        // only once it sees that connection closed.
        let log = Log::open_waiting(&cfg.database.url, LOG_WAIT_SECS).await?;
        // A removal stopped after its record: its content goes now.
        if let Err(e) = log.finish_removals().await {
            tracing::warn!("could not finish removals (has `magnus migrate` run since this release was installed?): {e:#}");
        }
        let mut state = State::default();
        for e in log.load().await? {
            state.apply(&e);
        }
        crate::memory::give_back();
        let vault = Arc::new(Vault::open(&cfg.server.state_dir)?);
        vault.bind_unbound()?;
        if state.vault.kill_switch() {
            vault.seal();
        }
        let accounts = crate::accounts::Accounts::open(&cfg.database.url, cfg.sign_in.clone()).await?;
        let devices = crate::devices::Devices::open(&cfg.server.state_dir)?;
        let oidc = crate::admin_app::identity_provider::Slot::at_boot(&cfg, &state, vault.clone())?;
        let adapters = Adapters::new(&cfg.server.state_dir, vault.clone(), &cfg.adapters, cfg.host.clone());
        let writer = crate::commit::Writer::new(log, state, cfg!(debug_assertions).then(|| cfg.server.state_dir.clone()));
        let initial_seq = writer.last_seq.load(std::sync::atomic::Ordering::Acquire);
        let live_text = Arc::new(Live { tx: tokio::sync::broadcast::channel(1024).0, so_far: Mutex::new(HashMap::new()) });
        let k = Arc::new(Kernel {
            web: Web::new(&cfg.web)?,
            sandboxes: Sandboxes::new(cfg.sandbox.clone(), &cfg.server.state_dir),
            brokered: crate::brokered::Brokered::new(cfg.sandbox.clone(), cfg.brokered.clone(), &cfg.server.state_dir),
            browser: crate::browser::Browser::new(cfg.browser.clone(), &cfg.server.state_dir, cfg.host.clone()),
            mcp: Mcp::new()?.allowing_private(cfg.web.allow_private_networks),
            adapters,
            relay_keys: crate::connectors::relay::Keys::at_boot(cfg.relay.as_ref(), &vault),
            connecting: Default::default(),
            vault,
            accounts,
            devices,
            oidc,
            log: writer.log.clone(),
            writer,
            decide: DecideLocks::default(),
            account_changes: tokio::sync::Mutex::new(()),
            notes: tokio::sync::Mutex::new(()),
            drivers: Mutex::new(HashSet::new()),
            leases: Mutex::new(HashMap::new()),
            live_tools: tokio::sync::Mutex::new(HashMap::new()),
            refused_apps: Mutex::new(HashMap::new()),
            handle_reservations: Mutex::new(HashMap::new()),
            live_text,
            spend_holds: Default::default(),
            knowledge: crate::knowledge_index::Index::new(&cfg.database.url),
            recall: crate::recall::Recall::new(&cfg.database.url),
            approved_edits: Mutex::new(HashMap::new()),
            capture: Mutex::new(Capture::default()),
            invalidations: tokio::sync::broadcast::channel(crate::api::events_sse::INVALIDATION_CHANNEL_CAPACITY).0,
            person_seq: Mutex::new((initial_seq, HashMap::new())),
            edits_teach: Default::default(),
            channel_links: Default::default(),
            slack: Default::default(),
            email_cc: Default::default(),
            msteams: Default::default(),
            whatsapp: Default::default(),
            sign_in_limits: Default::default(),
            sse_slots: Default::default(),
            push_subs_gate: Default::default(),
            router: crate::run::router::ModelRouter::new(),
            virtual_displays: Default::default(),
            workflow_recorder: crate::workflow::Recorder::new(),
            due_notify: tokio::sync::Notify::new(),
            pending_tool_refreshes: Mutex::new(HashMap::new()),
            refreshing_tools: Mutex::new(HashSet::new()),
            due_index_cache: Mutex::new(((-1, 0, 0, 0), crate::attention::DueIndex::default())),
            cfg,
        });
        k.emit("kernel", Ev::KernelBoot { version: HARNESS_VERSION.into(), pid: std::process::id(), instructions: crate::run::instructions_version() }).await?;
        // A kill switch a crash cut short is engaged again before anything
        // else runs: until it is recorded, the schedule and action gates do
        // not see it. Revoking its sign-ins at their providers goes on in
        // the background.
        k.finish_kill_switch().await;
        // Reconcile pre-existing legacy vault sign-ins and any interrupted
        // pending connection generations before the first poll runs (R14).
        k.reconcile_legacy_vault_connections().await;
        k.reconcile_pending_connections().await;
        // Items left open under asks spec rev 140 retired are put in their
        // current form before any run is driven (`legacy_items`).
        let retired = k.retire_legacy_items().await?;
        if retired > 0 {
            tracing::info!("retired {retired} items of asks no longer made");
        }
        // Memory filed before the memory update is history, never served (once).
        let archived = k.archive_memory_before(crate::memory_fresh_start::MEMORY_FRESH_START).await?;
        if archived > 0 {
            tracing::info!("archived {archived} memories filed before the memory update");
        }
        // News the reviews told over and over is told once (`review_news`).
        let repeats = k.dismiss_repeated_news().await?;
        if repeats > 0 {
            tracing::info!("dismissed {repeats} observations that repeat a newer one");
        }
        // The search index catches up with the log (a restore, a missed
        // write, a new embedding model) without holding up the boot, and
        // retries what it could not take.
        crate::knowledge_index::schedule(&k);
        // Guest processes did not survive the restart; tell runs that used a sandbox (K20).
        let restarted: Vec<(String, u32)> = k.read(|s| {
            s.runs.values().filter(|r| !r.status.terminal() && r.intents.values().any(|i| i.tool.starts_with("sandbox_"))).map(|r| (r.id.clone(), r.replies.len() as u32)).collect()
        });
        for (run, step) in restarted {
            k.emit("kernel", Ev::Notice { run, step, text: "The server restarted. Processes in your sandbox were stopped; files in /workspace are kept.".into() }).await?;
        }
        Ok(k)
    }

    /// Ready events for the log, under the write lock: a secret typed into
    /// chat is masked so it is never written (spec, Typed secrets), and each
    /// document version is numbered, never shared, counting on after removal.
    fn number<'a>(&self, s: &State, evs: impl Iterator<Item = &'a mut Ev>) {
        let mut last: HashMap<String, u32> = HashMap::new();
        for ev in evs {
            crate::typed_secrets::mask_event(ev);
            if let Ev::BundleWritten(crate::events::BundleWrittenPayload { path, version, .. }) = ev {
                let n = last.get(path.as_str()).copied().unwrap_or_else(|| s.library.bundle_last().get(path.as_str()).copied().unwrap_or(0)) + 1;
                last.insert(path.clone(), n);
                *version = n;
            }
        }
    }

    /// Append an event, then apply it. Only correctness writes come here (K6).
    pub async fn emit(&self, actor: &str, ev: Ev) -> Result<Event> {
        let t = Instant::now();
        let e = self.emit_all(vec![(actor, ev)]).await?.pop().context("the log gave back no event")?;
        let us = t.elapsed().as_micros() as u64;
        let mut c = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        c.total_us += us;
        c.max_us = c.max_us.max(us);
        c.recent.push_back(us);
        if c.recent.len() > 2000 {
            c.recent.pop_front();
        }
        Ok(e)
    }

    /// Append several events, each with its actor, in one write and apply
    /// them together: no reader sees some of them without the rest, and no
    /// crash leaves some of them out. Each document version is numbered and
    /// a secret typed into chat masked under the write lock (`number`).
    pub async fn emit_all(&self, evs: Vec<(&str, Ev)>) -> Result<Vec<Event>> {
        let owned: Vec<(String, Ev)> = evs.into_iter().map(|(a, e)| (a.to_string(), e)).collect();
        match self.try_emit_all::<(), std::convert::Infallible>(|_| CheckedPlan::Emit(owned, ())).await? {
            crate::commit::WriteOutcome::Committed { events, .. } => Ok(events),
            crate::commit::WriteOutcome::Replayed(()) => Ok(Vec::new()),
            crate::commit::WriteOutcome::Conflict(never) => match never {},
        }
    }

    /// Evaluate `decide` against the current projected state under the single
    /// writer lock. On `CheckedPlan::Emit`, numbers documents, resolves content
    /// owners, appends atomically, projects into `State`, and runs the standard
    /// post-commit hooks (capture accounting, per-person sequence tracking, SSE
    /// invalidations, and knowledge indexing). `Replay` and `Conflict` perform
    /// no log write and trigger no post-commit hooks.
    pub async fn try_emit_all<R, E>(&self, decide: impl FnOnce(&State) -> CheckedPlan<R, E>) -> Result<crate::commit::WriteOutcome<R, E>> {
        let mut owners_out: Vec<Option<String>> = Vec::new();
        let outcome = self
            .writer
            .try_write(|s| match decide(s) {
                CheckedPlan::Emit(mut evs, receipt) => {
                    self.number(s, evs.iter_mut().map(|(_, e)| e));
                    // A run started in this batch is the person's of its TaskCreated.
                    let mut runs = HashMap::new();
                    let owners: Vec<Option<String>> = evs
                        .iter()
                        .map(|(_, ev)| {
                            if let Ev::TaskCreated { run, person, .. } = ev {
                                runs.insert(run.clone(), person.clone());
                            }
                            s.content_owner(ev, &runs)
                        })
                        .collect();
                    owners_out = owners.clone();
                    crate::commit::WritePlan::Append(crate::commit::Batch { evs, owners }, receipt)
                }
                CheckedPlan::Replay(receipt) => crate::commit::WritePlan::Replay(receipt),
                CheckedPlan::Conflict(conflict) => crate::commit::WritePlan::Conflict(conflict),
            })
            .await?;
        if let crate::commit::WriteOutcome::Committed { events, receipt } = outcome {
            self.after_commit(&events, owners_out).await;
            return Ok(crate::commit::WriteOutcome::Committed { events, receipt });
        }
        Ok(outcome)
    }

    async fn after_commit(&self, es: &[Event], owners_out: Vec<Option<String>>) {
        if es.is_empty() {
            return;
        }
        self.capture.lock().unwrap_or_else(|e| e.into_inner()).appends += es.len() as u64;
        {
            let mut pseq = self.person_seq.lock().unwrap_or_else(|e| e.into_inner());
            for (ev, owner) in es.iter().zip(owners_out) {
                match owner.as_ref() {
                    Some(pid) => {
                        let e = pseq.1.entry(pid.clone()).or_insert(0);
                        *e = (*e).max(ev.seq);
                    }
                    None => pseq.0 = pseq.0.max(ev.seq),
                }
                let domains = crate::api::events_sse::invalidation_domains(&ev.ev);
                if !domains.is_empty() {
                    let _ = self.invalidations.send(crate::api::events_sse::Invalidation { seq: ev.seq, person: owner, domains });
                }
            }
        }
        // Wake the ordered due scheduler on attention, connection, schedule, wait, or plan commits.
        let mut wake_due = false;
        for ev in es {
            if matches!(
                &ev.ev,
                Ev::Attention(_)
                    | Ev::ConnectionChanged(_)
                    | Ev::OpenWork(_)
                    | Ev::Staged(_)
                    | Ev::ScheduleChanged { .. }
                    | Ev::ScheduleSet { .. }
                    | Ev::FeedAdvanced(_)
                    | Ev::Suspended { .. }
                    | Ev::Resumed { .. }
            ) {
                wake_due = true;
            }
        }
        if wake_due {
            self.due_notify.notify_one();
        }
        // The knowledge index follows what this write changed.
        self.follow_index(es).await;
    }

    /// Debug builds only, for the sweep interleaving tests: while `<state_dir>/<gate>` exists, the sweep waits here after writing `what`
    /// to `<state_dir>/<ack>` so the test knows it arrived. Removing the gate lets it go on. Release builds, the only ones shipped, have none of this.
    #[cfg(debug_assertions)]
    async fn debug_gate(&self, gate: &str, ack: &str, what: &str) {
        let dir = &self.cfg.server.state_dir;
        if !dir.join(gate).exists() {
            return;
        }
        const HOLD_MOST: Duration = Duration::from_secs(120);
        const POLL: Duration = Duration::from_millis(10);
        let _ = std::fs::write(dir.join(ack), what);
        let start = std::time::Instant::now();
        while dir.join(gate).exists() && start.elapsed() < HOLD_MOST {
            tokio::time::sleep(POLL).await;
        }
        let _ = std::fs::remove_file(dir.join(ack));
    }

    /// Debug builds only: the firing gate for the sweep race test (#261).
    #[cfg(debug_assertions)]
    pub(crate) async fn sweep_gate(&self, schedule: &str) {
        self.debug_gate("sweep-gate", "sweep-gated", schedule).await;
    }

    /// Debug builds only: the release gate for the stale-release test (#318).
    #[cfg(debug_assertions)]
    pub(crate) async fn release_gate(&self, schedule: &str) {
        self.debug_gate("release-gate", "release-gated", schedule).await;
    }

    pub async fn run_events(&self, run: &str) -> Result<Vec<Event>> {
        self.log.run_events(run).await
    }

    pub async fn output_bytes(&self, run: &str, id: &str) -> Result<Option<(String, String, Vec<u8>)>> {
        self.log.output(run, id).await
    }

    pub fn read<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        #[cfg(test)]
        let _held = read_nesting::Held::enter();
        f(&self.writer.state.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn last_seq(&self) -> i64 {
        self.writer.last_seq.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn seq_for_person(&self, person_id: &str) -> i64 {
        let pseq = self.person_seq.lock().unwrap_or_else(|e| e.into_inner());
        pseq.1.get(person_id).copied().unwrap_or(0).max(pseq.0)
    }

    pub fn identity(&self) -> Option<Arc<dyn crate::identity::Identity>> {
        self.oidc.get().map(|o| o as Arc<dyn crate::identity::Identity>)
    }

    /// Start driving a run if nothing is.
    /// The files a run's sandbox starts with: its task's attachments and
    /// the library files it was given, recalled for its person.
    async fn set_inputs(&self, run: &str) -> Result<()> {
        // An ended run is given none: nothing would let go of them.
        let Some(task) = self.read(|s| s.runs.get(run).filter(|r| !r.status.terminal()).map(|r| r.task.clone())) else { return Ok(()) };
        let mut files: Vec<_> = self.read(|s| s.attachments.get(&task).cloned().unwrap_or_default()).into_iter().filter(|a| !crate::attachment::is_outside(a)).collect();
        files.extend(self.given_files(&task).await?);
        if !files.is_empty() {
            use base64::Engine;
            let decoded = files
                .iter()
                .filter_map(|a| {
                    let data = base64::engine::general_purpose::STANDARD.decode(a["data_b64"].as_str()?).ok()?;
                    Some((a["name"].as_str()?.to_string(), data))
                })
                .collect();
            self.sandboxes.set_inputs(run, decoded);
        }
        Ok(())
    }

    pub fn wake(self: &Arc<Self>, run: &str) {
        if !self.drivers.lock().unwrap_or_else(|e| e.into_inner()).insert(run.to_string()) {
            return;
        }
        let k = self.clone();
        let run = run.to_string();
        tokio::spawn(async move {
            let r = match k.set_inputs(&run).await {
                Ok(()) => Box::pin(k.clone().drive(&run)).await,
                Err(e) => Err(e),
            };
            k.drivers.lock().unwrap_or_else(|e| e.into_inner()).remove(&run);
            if let Err(e) = r {
                tracing::error!("run {run}: {e:#}");
                // Stop it with a notice rather than retry it unseen (K24).
                let running = k.read(|s| s.runs.get(&run).is_some_and(|r| r.status == Status::Running));
                if running {
                    let title = match k.read(|s| s.runs.get(&run).cloned()) {
                        Some(r) => k.title_of(&r).await,
                        None => String::new(),
                    };
                    if let Err(e2) = k.suspend_with_notice(&run, "error", format!("Stopped by an error: {title}"), serde_json::json!({ "error": format!("{e:#}") })).await {
                        tracing::error!("run {run}: could not record the error: {e2:#}");
                    }
                }
            }
        });
    }

    pub fn any_driving(&self) -> bool {
        !self.drivers.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    pub fn driving(&self, run: &str) -> bool {
        self.drivers.lock().unwrap_or_else(|e| e.into_inner()).contains(run)
    }

    /// The adapter and model new runs use unless the person chooses one.
    pub fn default_model(&self) -> (String, String) {
        let m = &self.cfg.model;
        self.read(|s| s.org.model().clone()).unwrap_or_else(|| (m.adapter.clone(), m.name.clone()))
    }

    /// The models a person may choose for a task or a chat message: each
    /// adapter's catalog as its provider lists it now. An adapter whose
    /// provider does not answer (not signed in, unreachable) offers none.
    pub async fn models(&self) -> Vec<(String, Vec<String>)> {
        // A provider an admin disabled offers nothing.
        let off = self.read(|s| s.org.providers_off().clone());
        let ids: Vec<String> = self.adapters.list().await.into_iter().map(|(id, ..)| id).filter(|id| !off.contains(id)).collect();
        let lists = futures::future::join_all(ids.iter().map(|id| self.adapters.catalog(id))).await;
        ids.into_iter()
            .zip(lists)
            .filter_map(|(id, ev)| match ev {
                Ok(magnus_adapter_proto::Event::Catalog { models }) if !models.is_empty() => Some((id, models.into_iter().map(|m| m.id).collect())),
                _ => None,
            })
            .collect()
    }

    /// A model the person chose, checked against its adapter's catalog. The
    /// server's own default needs no check.
    pub async fn check_model(&self, adapter: &str, model: &str) -> std::result::Result<(), String> {
        crate::spend::paid::provider_on(self, adapter)?;
        if self.default_model() == (adapter.to_string(), model.to_string()) {
            return Ok(());
        }
        if self.adapters.list().await.iter().all(|(id, ..)| id != adapter) {
            return Err(format!("no adapter {adapter}"));
        }
        match self.adapters.catalog(adapter).await {
            Ok(magnus_adapter_proto::Event::Catalog { models }) if models.iter().any(|m| m.id == model) => Ok(()),
            Ok(magnus_adapter_proto::Event::Catalog { .. }) => Err(format!("{adapter} does not offer {model}")),
            Ok(_) => Err(format!("{adapter} sent no model list")),
            Err(e) => Err(format!("{adapter} cannot list its models: {e:#}")),
        }
    }

    /// Keep runs moving: restart drivers for running runs, wake due timers,
    /// start scheduled tasks, return ended tasks' outcomes to their threads.
    pub async fn sweep(self: Arc<Self>) {
        loop {
            let now = chrono::Utc::now();
            self.reconcile_legacy_vault_connections().await;
            self.reconcile_pending_connections().await;
            // People's schedules (`schedule_sweep`).
            self.sweep_schedules(now).await;
            let (running, due): (Vec<String>, Vec<(String, u32)>) = self.read(|s| {
                let running = s.runs.values().filter(|r| r.status == Status::Running).map(|r| r.id.clone()).collect();
                let due = s
                    .runs
                    .values()
                    .filter(|r| {
                        r.status == Status::Suspended && matches!(r.reason.as_deref(), Some("timer" | "provider" | "usage_limit")) && r.wait_until.is_some_and(|t| t <= now)
                    })
                    .map(|r| (r.id.clone(), r.replies.len() as u32))
                    .collect();
                (running, due)
            });
            // What the model is told and the resume, in one write: a crash
            // between them left the run waiting with the wait's end told,
            // and told again on the next sweep.
            for (run, step) in due {
                let told = Ev::Notice { run: run.clone(), step, text: format!("It is now {}. Your wait has ended.", now.to_rfc3339()) };
                if self.emit_all(vec![("kernel", told), ("kernel", Ev::Resumed { run: run.clone() })]).await.is_ok() {
                    self.wake(&run);
                }
            }
            for run in running {
                if !self.driving(&run) {
                    self.wake(&run);
                }
            }
            // Reclaim expired delivery leases and drain pending durable deliveries via DueIndex.
            self.reclaim_expired_leases(now).await;
            self.drain_pending_deliveries(now).await;
            // The proactive loop's own wakes: cadence, overnight, coming-up schedules, due commitments and stale approvals (#237).
            self.settle_background().await;
            self.return_outcomes().await;
            self.review_due(now).await;
            // Approved plans whose time has come (staging/plan.rs).
            Box::pin(self.send_planned(now)).await;
            // Scheduled polls of watched reads (#406) and off-path tool catalog refresh.
            self.poll_due(now).await;
            self.refresh_stale_tool_catalogs().await;
            self.expire_notes().await;
            let wait = self.next_sweep_wait(chrono::Utc::now(), SWEEP_TICK_MS, MAX_SWEEP_RECOVERY_MS);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.due_notify.notified() => {}
            }
        }
    }

    /// Release a run's resources when it stops moving.
    pub async fn on_stop(&self, run: &str, terminal: bool) {
        self.leases.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, holder| holder != run);
        if terminal {
            self.end_run(run).await;
        } else {
            self.sandboxes.stop(run).await;
        }
    }

    pub async fn suspend(&self, run: &str, reason: &str, item: Option<String>) -> Result<()> {
        self.emit("kernel", Ev::Suspended { run: run.into(), reason: reason.into(), item }).await?;
        self.on_stop(run, false).await;
        Ok(())
    }

    /// Stop a run on an inbox item (`item`, when it is new) in one write:
    /// nobody sees the item while the run still shows as running.
    pub async fn suspend_on(&self, run: &str, reason: &str, id: String, item: Option<Ev>) -> Result<()> {
        // Background work waits on its person only for an ask (spec rev
        // 142: it asks when Auto Review says ask; `background_work`). Any
        // other stop ends it, and the next wake tries again. The log keeps
        // why, for the run inspector; the person sees nothing.
        if self.run_kind(run).is_background() && !crate::halts::is_kill(reason) && !self.read(|s| s.background_waits(reason)) {
            let rid = run.to_string();
            let why = format!("background work ended rather than wait on its person ({reason})");
            let _ = self
                .try_emit_all::<(), ()>(move |s| {
                    if s.runs.get(&rid).is_none_or(|r| r.status.terminal()) {
                        return CheckedPlan::Replay(());
                    }
                    let mut evs = vec![("kernel".into(), Ev::Failed { run: rid.clone(), reason: why.clone(), by: "kernel".into() })];
                    evs.extend(crate::run::disposition::build_atomic_settlement_events(s, &rid, false));
                    CheckedPlan::Emit(evs, ())
                })
                .await?;
            self.on_stop(run, true).await;
            return Ok(());
        }
        let stop = Ev::Suspended { run: run.into(), reason: reason.into(), item: Some(id) };
        self.emit_all(item.into_iter().chain([stop]).map(|e| ("kernel", e)).collect()).await?;
        self.on_stop(run, false).await;
        Ok(())
    }

    /// Code stops a run and tells the person why, with the evidence (K24).
    /// A sub-agent hitting its own budget slice returns control to its parent
    /// rather than spamming the person with a blocking approval card per child.
    pub async fn suspend_with_notice(&self, run: &str, reason: &str, summary: String, details: serde_json::Value) -> Result<()> {
        if reason == "budget" && self.read(|s| s.sub_agents.get(run).is_some()) {
            let rid = run.to_string();
            let why = summary;
            let _ = self
                .try_emit_all::<(), ()>(move |s| {
                    if s.runs.get(&rid).is_none_or(|r| r.status.terminal()) {
                        return CheckedPlan::Replay(());
                    }
                    let mut evs = vec![("kernel".into(), Ev::Failed { run: rid.clone(), reason: why.clone(), by: "kernel".into() })];
                    evs.extend(crate::run::disposition::build_atomic_settlement_events(s, &rid, false));
                    CheckedPlan::Emit(evs, ())
                })
                .await?;
            self.on_stop(run, true).await;
            return Ok(());
        }
        let (task, person) = self.read(|s| s.runs.get(run).map(|r| (r.task.clone(), r.person.clone()))).unwrap_or_default();
        let (id, ev) = notice_event(Some(task), Some(run.into()), person, summary, serde_json::json!({ "reason": reason, "evidence": details }));
        self.suspend_on(run, reason, id, Some(ev)).await
    }

    /// Background work left waiting on its person for anything but an ask
    /// (`background_work`): each such run ends, and every card it put up
    /// that is neither one of its outputs nor an ask is put away.
    pub async fn settle_background(&self) {
        let settled_runs = self
            .try_emit_all::<Vec<String>, ()>(|s| {
                let (runs, items) = s.background_to_settle();
                if runs.is_empty() && items.is_empty() {
                    return CheckedPlan::Replay(Vec::new());
                }
                let mut evs: Vec<(String, Ev)> = items
                    .into_iter()
                    .map(|id| ("kernel".into(), Ev::ItemResolved { id, decision: "dismiss".into(), scope: None, text: Some("background work: not the person's to answer".into()) }))
                    .collect();
                for r in &runs {
                    evs.push(("kernel".into(), Ev::Failed { run: r.clone(), reason: "background work ended rather than wait on its person".into(), by: "kernel".into() }));
                    evs.extend(crate::run::disposition::build_atomic_settlement_events(s, r, false));
                }
                CheckedPlan::Emit(evs, runs)
            })
            .await;
        if let Ok(crate::commit::WriteOutcome::Committed { receipt: runs, .. }) = settled_runs {
            for r in &runs {
                self.on_stop(r, true).await;
            }
        }
    }

    /// A notice in the person's inbox (something ended or stopped, with the
    /// evidence) as an event, to be written in the same write as what it
    /// tells of (`emit_all`, K24).
    pub fn notice_to(&self, task: Option<String>, run: Option<String>, person: String, summary: String, details: serde_json::Value) -> Ev {
        notice_event(task, run, person, summary, details).1
    }

    /// The sweep writes an event and its notice; if the write fails, both
    /// are left unwritten and the next sweep tries again, so it is logged
    /// rather than returned.
    pub(crate) async fn tell(&self, evs: Vec<(&str, Ev)>) {
        if let Err(e) = self.emit_all(evs).await {
            tracing::error!("sweep: {e:#}");
        }
    }

    /// A run's notice as an event, to be written in the same write as what
    /// it tells of (`emit_all`): a failure is never seen, nor left by a
    /// crash, without its notice (K24).
    pub fn notice_of(&self, run: &crate::state::Run, summary: String, details: serde_json::Value) -> Ev {
        self.notice_to(Some(run.task.clone()), Some(run.id.clone()), run.person.clone(), summary, details)
    }

    /// The task's title, or the start of what the person asked, recalled
    /// for its person. A notice still goes when it cannot be recalled.
    pub async fn title_of(&self, run: &crate::state::Run) -> String {
        let Some(t) = self.read(|s| s.tasks.get(&run.task).cloned()) else { return String::new() };
        self.task_title(&t, Some(run)).await.unwrap_or_else(|e| {
            tracing::warn!("recall the title of {}: {e:#}", t.task_id);
            String::new()
        })
    }

    /// A schedule's title for a notice: a notice still goes when it cannot
    /// be recalled.
    pub async fn schedule_title_for_notice(&self, sc: &crate::state::Schedule) -> String {
        self.schedule_title(sc).await.unwrap_or_else(|e| {
            tracing::warn!("recall the title of schedule {}: {e:#}", sc.id);
            String::new()
        })
    }

    /// The run's last few tool results, for a notice's evidence.
    pub fn last_results(&self, run: &crate::state::Run) -> Vec<serde_json::Value> {
        let r = self.read(|s| s.runs.get(&run.id).cloned()).unwrap_or_else(|| run.clone());
        r.results_in_order().into_iter().rev().take(3).collect()
    }

    /// In a chat turn: the actions the person asked for (start a task,
    /// propose a schedule) that failed and were not made good later, with
    /// the reason.
    pub fn unfinished_chat_actions(&self, run: &crate::state::Run) -> Vec<serde_json::Value> {
        let r = self.read(|s| s.runs.get(&run.id).cloned()).unwrap_or_else(|| run.clone());
        let mut out: Vec<serde_json::Value> = vec![];
        for tool in ["create_task", "create_schedule"] {
            // Each attempt with its title and whether it worked, in order.
            let tried: Vec<(String, bool, String)> = r
                .replies
                .iter()
                .flat_map(|x| x.calls())
                .filter(|c| c.tool() == Some(tool))
                .filter_map(|c| {
                    r.results.get(&c.id).map(|x| (c.input().map(|i| i["title"].as_str().unwrap_or_default().trim().to_lowercase()).unwrap_or_default(), x.is_error, x.text.clone()))
                })
                .collect();
            // A failed attempt is made good by a later success of the same
            // thing (the same title, or any title when it had none); one
            // success makes good one failure.
            let mut used = vec![false; tried.len()];
            let mut failed = vec![];
            for (i, (title, err, text)) in tried.iter().enumerate() {
                if !err {
                    continue;
                }
                let later = (i + 1..tried.len()).find(|&j| !used[j] && !tried[j].1 && (title.is_empty() || tried[j].0 == *title));
                match later {
                    Some(j) => used[j] = true,
                    None => failed.push(text.clone()),
                }
            }
            if !failed.is_empty() {
                out.push(serde_json::json!({ "tool": tool, "attempts": tried.iter().filter(|t| t.1).count(), "error": failed.last() }));
            }
        }
        out
    }
}
