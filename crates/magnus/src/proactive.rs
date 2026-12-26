//! The proactive loop's settings and hours (behavior step 7, #237): each
//! person's working and quiet hours, review cadence and interruption
//! budget, resolved from their preferences over the deployment's config.
//! Anything unparsable falls back to the default; settings never break a
//! review.

mod windows;
use crate::events::Ev;
use crate::start::{Given, Origin, Start};
use crate::tools::Label;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::sync::Arc;
pub use windows::*;

/// A failed poll mark waits this long times its attempt before it is emitted again.
const MARK_RETRY_STEP_MS: u64 = 100;

impl crate::kernel::Kernel {
    /// Wake review runs whose time has come: cadence in working hours, once
    /// overnight, coming-up schedules, due commitments and stale approvals
    /// (#237). Called from the sweep.
    pub async fn review_due(self: &Arc<Self>, now: DateTime<Utc>) {
        if !self.cfg.proactive.on {
            return;
        }
        // Pushes that landed inside their gap poll once it passes.
        self.push_due(now).await;
        // Subscriptions at providers kept to what they should be.
        self.push_subs_due(now);
        // Everyone the server keeps: config people and those invited since.
        let people: Vec<String> = self.people().ids();
        let actions = self.read(|s| {
            struct PerPerson {
                st: Settings,
                m: u32,
                today: String,
                last: Option<DateTime<Utc>>,
                overnight: Option<String>,
                event: Option<(String, Option<Ended>)>,
            }
            let mut active: std::collections::HashMap<&str, PerPerson> = std::collections::HashMap::with_capacity(people.len());
            for person in &people {
                let start = crate::halts::Subject::new_work(person);
                if crate::halts::may_proceed(s, &start, crate::halts::Phase::Start).is_some() || s.reviewing(person) {
                    continue;
                }
                let prefs = s.identity.preferences_of(person).unwrap_or(&serde_json::Value::Null);
                let st = settings(&self.cfg.proactive, prefs);
                let m = minutes_at(now, st.tz);
                let today = day_key(now, st.tz);
                let last = s.inbox.reviews_last().get(person).cloned();
                let overnight = s.inbox.reviews_overnight().get(person).cloned();
                active.insert(person.as_str(), PerPerson { st, m, today, last, overnight, event: None });
            }
            if active.is_empty() {
                return Vec::new();
            }
            for sc in s.arrangements.schedules().values() {
                if sc.paused.is_some() {
                    continue;
                }
                let Some(p) = active.get_mut(sc.person.as_str()) else { continue };
                if p.event.is_some() {
                    continue;
                }
                if sc.next_due().is_some_and(|d| d > now && d <= now + chrono::Duration::minutes(p.st.every_minutes as i64))
                    && !s.inbox.wake_marks().get(&format!("{}:schedule {}", sc.person, sc.id)).is_some_and(|d| d == &p.today)
                {
                    p.event = Some((schedule_reason(&sc.id), None));
                }
            }
            for c in s.arrangements.commitments().values() {
                let Some(p) = active.get_mut(c.person.as_str()) else { continue };
                if p.event.is_some() {
                    continue;
                }
                if commitment_ready_to_wake(s, c, p.st.tz, now) {
                    p.event = Some((commitment_reason(&c.id), None));
                }
            }
            for person in &people {
                let Some(p) = active.get_mut(person.as_str()) else { continue };
                if p.event.is_some() {
                    continue;
                }
                if let Some(id) = crate::open_work::due_to_wake(s, person, p.st.tz, now) {
                    p.event = Some((crate::open_work::reason(&id, crate::open_work::Why::Due), None));
                }
            }
            for i in s.inbox.items().values() {
                if i.kind != "approval" || i.resolution.is_some() || now.signed_duration_since(i.created_at).num_minutes() < 30 {
                    continue;
                }
                let Some(p) = active.get_mut(i.person.as_str()) else { continue };
                if p.event.is_some() {
                    continue;
                }
                if !s.inbox.wake_marks().get(&format!("{}:approval {}", i.person, i.id)).is_some_and(|d| d == &p.today) {
                    p.event = Some((approval_reason(&i.id), None));
                }
            }
            let mut ended_tasks: std::collections::HashMap<&str, (DateTime<Utc>, String, &'static str, String, Label)> = std::collections::HashMap::new();
            for t in s.tasks.values() {
                let Some(p) = active.get(t.person.as_str()) else { continue };
                if p.event.is_some() || !s.end_wakes_review(&t.run_id) {
                    continue;
                }
                let Some(r) = s.runs.get(&t.run_id) else { continue };
                let verb = match r.status {
                    crate::state::Status::Completed => "done",
                    crate::state::Status::Failed => "failed",
                    _ => continue,
                };
                let Some(ended) = r.ended_at else { continue };
                if now.signed_duration_since(ended).num_seconds() < 30 || s.inbox.wake_marks().contains_key(&format!("{}:task {}", t.person, t.task_id)) {
                    continue;
                }
                if ended_tasks.get(t.person.as_str()).is_none_or(|(prev, ..)| ended > *prev) {
                    let label = Label { untrusted: r.untrusted, private: r.private };
                    ended_tasks.insert(t.person.as_str(), (ended, t.task_id.clone(), verb, r.summary.clone().unwrap_or_default(), label));
                }
            }
            for (person, (_, id, verb, outcome, label)) in ended_tasks {
                if let Some(p) = active.get_mut(person) {
                    if p.event.is_none() {
                        p.event = Some((format!("task {id} {verb}"), Some(Ended { task: id, outcome, label })));
                    }
                }
            }
            people
                .iter()
                .filter_map(|person| {
                    let p = active.remove(person.as_str())?;
                    if let Some((reason, ended)) = p.event {
                        let open = crate::open_work::of_reason(&reason).map(|(id, why)| (id.to_string(), why));
                        Some((person.clone(), Some((reason, ended, open)), false))
                    } else if in_window(p.m, p.st.working) && p.last.is_none_or(|t| now.signed_duration_since(t).num_minutes() >= p.st.every_minutes as i64) {
                        Some((person.clone(), None, true))
                    } else if !in_window(p.m, p.st.working) && p.overnight.as_deref() != Some(p.today.as_str()) {
                        Some((person.clone(), Some(("overnight".into(), None, None)), false))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        let due_init = self.due_initiatives(now);
        for (person, immediate, check_cadence) in actions {
            if let Some((reason, ended, open)) = immediate {
                self.start_review(&person, reason, ended, open).await;
            } else if check_cadence && due_init.contains(&person) && self.initiative_eligible(&person, now) {
                self.start_review(&person, "cadence".into(), None, None).await;
            }
        }
    }

    /// Poll watched reads whose interval has passed (#406). Called
    /// from the sweep beside the review wakes. Each due watch starts
    /// one minimal polling run; its answer diffs through the same hook
    /// as any read, so items nobody reads still wake. Polls run even
    /// while a review is active: a cheap read waits for nothing. Only
    /// watches the person can currently use are polled: the effective
    /// connector list (a turned-off app is skipped), and only when
    /// they are connected and the account the watch reads through is
    /// there and has not lapsed (#418). A run that cannot read is never
    /// started.
    pub async fn poll_due(self: &Arc<Self>, now: DateTime<Utc>) {
        if !self.cfg.proactive.on {
            return;
        }
        let due = self.due_polls(now);
        if due.is_empty() {
            return;
        }
        let connectors = self.connectors();
        for (person, app, tool) in due {
            let held = |a: Option<&str>| self.hold(&crate::halts::Subject::person_app(&person, a), crate::halts::Phase::Call).is_some();
            if held(None) || held(Some(&app)) {
                continue;
            }
            let Some(c) = connectors.iter().find(|c| c.name == app) else { continue };
            let Some(w) = c.watch.iter().find(|w| w.tool == tool && w.poll_minutes.is_some()) else { continue };
            if self.connected(c, &person) && self.watch_account(c, &person).is_some() {
                self.start_poll(&person, &c.name, w).await;
            }
        }
    }

    /// Emit a poll mark that survives a hiccuping event store (#438):
    /// the store is Postgres, and a lost mark re-polls every sweep.
    /// Three attempts with a short backoff; the caller warns loudly
    /// on final failure instead of silently dropping the mark.
    pub(crate) async fn emit_poll_mark<F, Fut>(mut emit: F) -> anyhow::Result<()>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let mut attempt = 0;
        loop {
            match emit().await {
                Ok(()) => return Ok(()),
                Err(err) if attempt < 2 => {
                    attempt += 1;
                    tracing::debug!("poll mark emit failed, retrying ({attempt}/2): {err:#}");
                    tokio::time::sleep(std::time::Duration::from_millis(MARK_RETRY_STEP_MS * attempt as u64)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Start one poll: the kernel calls the watched read itself, once,
    /// with the watch's arguments (`watch_reads::poll_read`). No model
    /// chooses the arguments and no task is made. The read's own diff
    /// wakes when there is news. The clock restarts when the poll starts,
    /// not when it answers, so a read that fails waits for its next
    /// interval instead of retrying every sweep; the failure is logged.
    pub(crate) async fn start_poll(self: &Arc<Self>, person: &str, app: &str, watch: &crate::config::Watch) {
        if let Err(e) = Self::emit_poll_mark(|| async {
            self.emit("kernel", crate::events::Ev::WatchPolled { person: person.into(), app: app.into(), tool: watch.tool.clone() }).await.map(|_| ())
        })
        .await
        {
            tracing::warn!("watch poll mark lost for {person} {app} after retries, polling again next sweep: {e:#}");
            return;
        }
        let (k, person, app, watch) = (self.clone(), person.to_string(), app.to_string(), watch.clone());
        tokio::spawn(async move {
            // One retry for a transient error (#419), then the next interval.
            for attempt in 1..=crate::watch_reads::POLL_READ_ATTEMPTS {
                match k.poll_read(&person, &app, &watch, Utc::now()).await {
                    Ok(()) => return,
                    Err(e) if attempt < crate::watch_reads::POLL_READ_ATTEMPTS => {
                        tracing::debug!("watch poll of {app}__{} for {person} failed, reading again: {e}", watch.tool);
                        tokio::time::sleep(crate::watch_reads::POLL_RETRY_WAIT).await;
                    }
                    Err(e) => tracing::warn!("watch poll of {app}__{} for {person} failed: {e}", watch.tool),
                }
            }
        });
    }

    /// Wake one review for an event (a task done or failed), unless one is
    /// already going or this task already woke one (#237, #383). The wake
    /// used to skip when any review had woken within five minutes, which
    /// silently dropped failures after a cadence review or a boot; a
    /// per-task mark is the precise dedup (a task ends once).
    pub(crate) async fn review_wake(self: &Arc<Self>, person: &str, reason: String, ended: Option<Ended>) -> bool {
        if !self.cfg.proactive.on {
            return false;
        }
        if self.read(|s| s.reviewing(person) || ended.as_ref().is_some_and(|e| s.inbox.wake_marks().contains_key(&format!("{person}:task {}", e.task)))) {
            return false;
        }
        self.start_review(person, reason, ended, None).await
    }

    /// Wake one review for new items in a connected app, unless one is
    /// already going (#369). Ambient arrivals gather for the configured
    /// interval anchored to the first pending item (`wake_budget::gathering`);
    /// `bypass_gather` is reserved solely for registered dependencies / tests.
    pub async fn review_wake_items(self: &Arc<Self>, person: &str, app: &str, n: usize, bypass_gather: bool) -> bool {
        if !self.cfg.proactive.on {
            return false;
        }
        let gather = self.cfg.proactive.arrival_gather_minutes.unwrap_or(crate::wake_budget::ARRIVAL_GATHER_MINUTES);
        if self.read(|s| s.reviewing(person) || (!bypass_gather && crate::wake_budget::gathering(s, person, Utc::now(), gather))) {
            return false;
        }
        self.start_review(person, format!("{n} new in {app}"), None, None).await
    }

    /// A watched tool answered for the person: diff its items against
    /// the last two answers, persisting durable delivery links before advancing
    /// the seen window so deferred items survive subsequent empty provider pages.
    /// No semantic pre-triage, keyword urgency filter, or hidden triage LLM call
    /// runs here: Magnus owns judgment over every eligible arrival (Revision 2).
    pub(crate) async fn note_watched(self: &Arc<Self>, person: &str, app: &str, remote: &str, watches: &[crate::config::Watch], data: &Value) -> bool {
        let mut matched = false;
        let now = Utc::now();
        for w in watches.iter().filter(|w| w.tool == remote) {
            let Some(mut ids) = crate::watch_reads::ids(data, &w.items, &w.id) else {
                tracing::warn!("{app}__{remote} answered with no items at {:?}: its watch does not match the answer", w.items);
                continue;
            };
            ids.sort();
            ids.dedup();
            let window = self.read(|s| s.watch.window(person, app, remote).cloned());
            let is_seed = window.is_none();
            let before = now;
            let fresh: Vec<&String> = match &window {
                Some(win) => ids.iter().filter(|id| !win.iter().any(|w| w.contains(*id))).collect(),
                // First read (seed, Revision 2 §1.2): evaluate every baseline item against
                // active conditional sends and waiting work without flooding ambient wakes.
                None => ids.iter().collect(),
            };
            let news = if fresh.is_empty() { Vec::new() } else { crate::open_work::news(w, data, &fresh) };
            let replies = if news.is_empty() {
                Vec::new()
            } else {
                match Box::pin(self.open_work_replies(person, app, &news, Some(before))).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("new items of {app}__{remote} for {person} not matched to what waits on them, reading again: {e:#}");
                        continue;
                    }
                }
            };
            if let Err(e) = self.commit_watch_matches_atomic(person, app, remote, ids, &news, &replies, is_seed, before).await {
                tracing::warn!("atomic watch commit for {person}/{app} failed: {e:#}");
                continue;
            }
            if !is_seed {
                matched = true;
            }
            self.drain_pending_deliveries(Utc::now()).await;
        }
        matched
    }

    /// Start the review run itself, enforcing per-class rolling capacity limits
    /// and protected owed reserves (`wake_budget::refused_for_class`).
    async fn start_review(self: &Arc<Self>, person: &str, reason: String, ended: Option<Ended>, open: Option<(String, crate::open_work::Why)>) -> bool {
        self.start_review_with_delivery(person, reason, ended, open, None, None).await
    }

    /// Start a background review or work turn with optional durable delivery
    /// source references and an atomic `DeliveryLease` claim.
    pub(crate) async fn start_review_with_delivery(
        self: &Arc<Self>,
        person: &str,
        reason: String,
        ended: Option<Ended>,
        open: Option<(String, crate::open_work::Why)>,
        delivery_refs: Option<String>,
        claim: Option<crate::attention::DeliveryClaim>,
    ) -> bool {
        let class = if open.is_some() || ended.is_some() { crate::wake_budget::WakeClass::Owed } else { crate::wake_budget::classify_reason(&reason) };
        let held = self.spend_holds.now();
        if let Some(why) = self.read(|s| crate::wake_budget::refused_for_class_with_holds(s, person, class, &self.cfg.proactive.capacity, Utc::now(), &held)) {
            tracing::debug!("no review for {person} ({reason}, {class:?}): {why}");
            return false;
        }
        // Work that came from a conversation carries on there (open_work/turn.rs).
        if let Some((id, why)) = &open {
            if let Some(thread) = self.read(|s| crate::open_work::turn_thread(s, person, id)) {
                return Box::pin(self.start_work_turn_with_delivery(person, id, *why, thread, delivery_refs.as_deref(), claim)).await;
            }
        }
        if open.as_ref().is_some_and(|(id, _)| self.read(|s| s.reviewing(person) || !s.open_work.get(id).is_some_and(|i| i.status.open() && !i.paused))) {
            return false;
        }
        let woke = match &open {
            Some((id, why)) => self.open_work_woke(person, id, *why, "review").await,
            None => String::new(),
        };
        let item_label = open.as_ref().and_then(|(id, _)| self.read(|s| s.open_work.get(id).map(|i| i.label)));
        let context = self.review_context(person, ended.as_ref()).await;
        let refs = delivery_refs.unwrap_or_default();
        let text = format!("Observed update ({reason}).\n\n{refs}{woke}{context}");
        // The outcome can quote what the task read: the review starts with
        // the ended run's taint, never clean (#390).
        let label = match (ended.map(|e| e.label), item_label) {
            (Some(a), Some(b)) => Some(a.join(b)),
            (a, b) => a.or(b),
        };
        let mut ready = match self.admit(Start::new(person, text, Origin::Background).given(Given { label, ..Default::default() })).await {
            Ok(ready) => ready,
            Err(e) => {
                tracing::warn!("review wake for {person}: {e:#}");
                return false;
            }
        };
        // Counted against the wake budget and leased in the same atomic checked write.
        let (task, run) = (ready.task.clone(), ready.run.clone());
        let claim_links: Option<Vec<String>> = claim.as_ref().map(|c| c.link_ids.clone());
        let open_check = open.clone();
        let person_check = person.to_string();
        ready.after("kernel", Ev::ReviewWoken { run: run.clone(), task, person: person.into(), reason });
        if let Some((id, why)) = open {
            ready.after("kernel", Ev::OpenWork(crate::open_work::Change::Woken { id, run: run.clone(), why }));
        }
        if let Some(c) = claim {
            ready.after("kernel", c.into_lease_event(Some(run)));
        }
        match self
            .go_checked(ready, move |s| {
                if s.reviewing(&person_check) {
                    return false;
                }
                if let Some((ref oid, why)) = open_check {
                    // When backed by durable `DeliveryLink` claims, each individual link is fenced
                    // by `DeliveryState::Pending` below, so overflow batches (>25 replies) remain
                    // eligible after batch 1 already recorded `Why::Replied`.
                    let check_woken = claim_links.is_none();
                    if !s.open_work.get(oid).is_some_and(|i| i.status.open() && !i.paused && (!check_woken || !i.woken.contains(&why))) {
                        return false;
                    }
                }
                if let Some(ref ids) = claim_links {
                    if !ids.iter().all(|id| s.attention.link(id).is_some_and(|l| l.state == crate::attention::DeliveryState::Pending)) {
                        return false;
                    }
                }
                true
            })
            .await
        {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("review wake for {person}: {e:#}");
                false
            }
        }
    }

    /// Wake a review once for a due standalone `attention` wait (registered
    /// without a `work_id`), atomically deactivating that wait generation under
    /// `go_checked` so it fires at most once.
    pub(crate) async fn start_standalone_wait_wake(self: &Arc<Self>, w: &crate::attention::WaitRecord) -> bool {
        let person = w.owner.as_str();
        if self.read(|s| s.reviewing(person) || !s.attention.wait(&w.wait_id).is_some_and(|cur| cur.active && cur.generation == w.generation)) {
            return false;
        }
        let reason = format!("attention wait {}", w.wait_id);
        let context = self.review_context(person, None).await;
        let text = format!("Observed update ({reason}).\n\n{context}");
        let mut ready = match self.admit(Start::new(person, text, Origin::Background)).await {
            Ok(ready) => ready,
            Err(e) => {
                tracing::warn!("standalone wait wake for {person}: {e:#}");
                return false;
            }
        };
        let (task, run) = (ready.task.clone(), ready.run.clone());
        let person_check = person.to_string();
        let wait_id = w.wait_id.clone();
        let expected_gen = w.generation;
        ready.after("kernel", Ev::ReviewWoken { run, task, person: person.into(), reason });
        ready.after(
            "kernel",
            Ev::Attention(crate::attention::Change::WaitChanged {
                v: 1,
                owner: w.owner.clone(),
                objective_id: w.objective_id.clone(),
                objective_revision: w.objective_revision.saturating_add(1),
                wait_id: w.wait_id.clone(),
                generation: w.generation.saturating_add(1),
                source_app: w.source_app.clone(),
                selector: None,
                due_at: w.due_at,
                expires_at: w.expires_at,
                active: false,
            }),
        );
        match self.go_checked(ready, move |s| !s.reviewing(&person_check) && s.attention.wait(&wait_id).is_some_and(|cur| cur.active && cur.generation == expected_gen)).await {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("standalone wait wake for {person}: {e:#}");
                false
            }
        }
    }

    /// The review's context: the ended task that woke it, if any, then
    /// unfinished work, schedules, approvals, open commitments, and
    /// attributable prior notification receipts as factual data.
    async fn review_context(&self, person: &str, ended: Option<&Ended>) -> String {
        let now = Utc::now();
        let (tasks, schedules, approvals, commitment_meta, prior_receipts) = self.read(|s| {
            let tasks = s
                .tasks
                .values()
                .filter(|t| t.person == person && !t.review && !t.poll && s.runs.get(&t.run_id).is_some_and(|r| !r.status.terminal()))
                .map(|t| (t.person.clone(), t.seq))
                .collect::<Vec<_>>();
            let schedules = s
                .arrangements
                .schedules()
                .values()
                .filter(|sc| sc.person == person)
                .map(|sc| {
                    format!(
                        "{}: {}{}",
                        sc.id,
                        sc.paused
                            .as_deref()
                            .map(|r| format!("paused ({r})"))
                            .unwrap_or_else(|| format!("next {}", sc.next_due().map(|d| d.to_rfc3339()).unwrap_or_else(|| "unscheduled".into()))),
                        if sc.failures.is_empty() { "" } else { " (failing)" }
                    )
                })
                .collect::<Vec<_>>();
            let approvals =
                s.inbox.items().values().filter(|i| i.person == person && i.kind == "approval" && i.resolution.is_none()).map(|i| i.summary.clone()).collect::<Vec<_>>();
            let commitment_meta = s
                .arrangements
                .commitments()
                .values()
                .filter(|c| c.person == person && c.status == "open")
                .map(|c| {
                    let zone = s.identity.zone(person);
                    let overdue = c.by.as_deref().and_then(|b| crate::commitments::due(b, zone)).is_some_and(|d| d < now);
                    (c.id.clone(), c.seq, c.by.clone(), overdue)
                })
                .collect::<Vec<_>>();
            let prior_receipts = crate::review_news::told(s, person, now)
                .into_iter()
                .take(10)
                .map(|i| format!("{} ({}, {}): {}", i.id, i.kind, i.created_at.to_rfc3339(), i.summary.chars().take(160).collect::<String>()))
                .collect::<Vec<_>>();
            (tasks, schedules, approvals, commitment_meta, prior_receipts)
        });
        let c_seqs: Vec<i64> = commitment_meta.iter().map(|(_, seq, ..)| *seq).collect();
        let c_content = if c_seqs.is_empty() { std::collections::HashMap::new() } else { self.recall.content(person, &c_seqs).await.unwrap_or_default() };
        let commitments: Vec<String> = commitment_meta
            .into_iter()
            .map(|(id, seq, by, overdue)| {
                let what = c_content.get(&seq).and_then(|v| v["what"].as_str()).unwrap_or_default();
                let to = c_content.get(&seq).and_then(|v| v["to"].as_str()).unwrap_or_default();
                let detail = match (what.is_empty(), to.is_empty()) {
                    (false, false) => format!(": {what} (to {to})"),
                    (false, true) => format!(": {what}"),
                    _ => String::new(),
                };
                format!("{id}{detail} (by {}){}", by.as_deref().unwrap_or("no date"), if overdue { ", OVERDUE" } else { "" })
            })
            .collect();
        let mut open = vec![];
        if let Ok(words) = self.words(tasks).await {
            open = self.read(|s| {
                s.tasks
                    .values()
                    .filter(|t| t.person == person && !t.review && !t.poll && s.runs.get(&t.run_id).is_some_and(|r| !r.status.terminal()))
                    .map(|t| format!("{}: {}", t.task_id, words.text(t.seq).chars().take(160).collect::<String>()))
                    .collect::<Vec<_>>()
            });
        }
        let section = |title: &str, items: Vec<String>| {
            if items.is_empty() {
                String::new()
            } else {
                format!("{title}:\n{}\n\n", items.iter().take(10).map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n"))
            }
        };
        // The ended task first: the unfinished-work section excludes it,
        // and the review cannot judge the failure without it (#383).
        let woke = ended.map(|e| format!("The task that woke this review:\n- {}: {}\n\n", e.task, e.outcome.chars().take(500).collect::<String>())).unwrap_or_default();
        format!(
            "{woke}{}{}{}{}{}",
            section("Unfinished work", open),
            section("Schedules", schedules),
            section("Approvals waiting", approvals),
            section("Open commitments", commitments),
            section("Prior notification receipts", prior_receipts)
        )
        .chars()
        .take(6000)
        .collect()
    }

    /// Now, or when quiet ends while it is quiet: when an observation or
    /// interruption may ask for attention (#237).
    pub fn notify_due(&self, person: &str) -> DateTime<Utc> {
        let prefs = self.read(|s| s.identity.preferences_of(person).cloned().unwrap_or(serde_json::Value::Null));
        let st = settings(&self.cfg.proactive, &prefs);
        let now = Utc::now();
        quiet_ends_at(now, st.tz, st.quiet).unwrap_or(now)
    }

    /// Deliver an interruption, or queue it as an observation: outside
    /// working hours or over budget it waits for the next session; in
    /// quiet hours it posts now and pings when quiet ends (#237). What
    /// the `interrupt` record says back.
    /// Whether the loop may `op` for this run (`State::loop_deny`).
    pub(crate) fn loop_deny(&self, run: &crate::state::Run, op: &str, tool: Option<&crate::policy::ToolFacts>) -> Option<String> {
        let person = self.person(&run.person);
        self.read(|s| s.loop_deny(run, person.as_ref(), op, tool))
    }

    pub async fn interrupt_for(&self, run: &crate::state::Run, what: &str, why: &str, call_id: &str) -> anyhow::Result<(String, bool)> {
        let prefs = self.read(|s| s.identity.preferences_of(&run.person).cloned().unwrap_or(serde_json::Value::Null));
        let st = settings(&self.cfg.proactive, &prefs);
        let now = Utc::now();
        if let Some(denied) = self.loop_deny(run, "interrupt", None) {
            // Denied like a spent budget: the news waits as an
            // observation when suggestions are allowed, else nothing is
            // queued (#368).
            if self.loop_deny(run, "suggest", None).is_none() {
                let at = quiet_ends_at(now, st.tz, st.quiet).unwrap_or(now);
                let item = self
                    .item(
                        run,
                        "observation",
                        what.to_string(),
                        serde_json::json!({ "why": why, "evidence": "queued: interruptions not permitted", "call_id": call_id, "notify_at": at.to_rfc3339() }),
                    )
                    .await?;
                return Ok((format!("Interruptions are not permitted ({denied}): queued as observation {item} for the next session."), false));
            }
            return Ok((format!("Interruptions and observations are not permitted ({denied}): nothing was queued."), true));
        }
        if !in_window(minutes_at(now, st.tz), st.working) {
            // The fallback queues an observation, so it needs the
            // suggest leave too: without it the denial would leak
            // through here (#402).
            if let Some(denied) = self.loop_deny(run, "suggest", None) {
                return Ok((format!("Outside working hours, and observations are not permitted ({denied}): nothing was queued."), true));
            }
            let at = window_next_start(now, st.tz, st.working).unwrap_or(now);
            let item = self
                .item(
                    run,
                    "observation",
                    what.to_string(),
                    serde_json::json!({ "why": why, "evidence": "queued: outside working hours", "call_id": call_id, "notify_at": at.to_rfc3339() }),
                )
                .await?;
            return Ok((format!("Outside working hours: queued as observation {item}; it pings at {}.", st.tz.local(at).format("%H:%M")), false));
        }
        let today = day_key(now, st.tz);
        let n = self.read(|s| s.inbox.interrupts().get(&run.person).filter(|(d, _)| *d == today).map(|(_, n)| *n).unwrap_or(0));
        if n >= st.per_day {
            // As above: the fallback is an observation, gated on
            // suggest (#402).
            if let Some(denied) = self.loop_deny(run, "suggest", None) {
                return Ok((format!("Interruption budget spent ({n} today), and observations are not permitted ({denied}): nothing was queued."), true));
            }
            let at = quiet_ends_at(now, st.tz, st.quiet).unwrap_or(now);
            let item = self
                .item(
                    run,
                    "observation",
                    what.to_string(),
                    serde_json::json!({ "why": why, "evidence": "queued: interruption budget spent", "call_id": call_id, "notify_at": at.to_rfc3339() }),
                )
                .await?;
            return Ok((format!("Interruption budget spent ({n} today): queued as observation {item} for the next session."), false));
        }
        let at = quiet_ends_at(now, st.tz, st.quiet).unwrap_or(now);
        let item = self.item(run, "interrupt", what.to_string(), serde_json::json!({ "why": why, "call_id": call_id, "notify_at": at.to_rfc3339() })).await?;
        if at > now {
            Ok((format!("Posted as interruption {item}; it pings when quiet ends at {}.", st.tz.local(at).format("%H:%M")), false))
        } else {
            Ok((format!("Delivered as interruption {item}."), false))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cadence::Zone;

    /// Watched ids come from the pointed array's id field; misshapen
    /// answers and id-less items yield nothing, never a wake (#369).
    /// Windows hold across midnight; garbage falls back to defaults.
    #[test]
    fn hours_windows_and_fallbacks() {
        assert!(in_window(600, (540, 1020)) && !in_window(1020, (540, 1020)));
        assert!(in_window(1400, (1320, 420)) && in_window(100, (1320, 420)) && !in_window(500, (1320, 420)));
        let cfg = crate::config::Proactive::default();
        let s = settings(&cfg, &serde_json::json!({ "working_hours": { "start": "xx", "end": "17:00" }, "timezone": "Mars/Olympus", "review_every_minutes": 0 }));
        assert_eq!((s.working, s.tz, s.every_minutes), ((540, 1020), Zone::Server, 60));
        assert_eq!(day_key(DateTime::parse_from_rfc3339("2026-11-07T06:30:00Z").unwrap().into(), Zone::Named(chrono_tz::America::Los_Angeles)), "2026-11-06");
        let ends = quiet_ends_at(DateTime::parse_from_rfc3339("2026-11-07T06:30:00Z").unwrap().into(), Zone::Named(chrono_tz::Tz::UTC), (1320, 420)).unwrap();
        assert_eq!(ends.to_rfc3339(), "2026-11-07T07:00:00+00:00");
        assert!(quiet_ends_at(DateTime::parse_from_rfc3339("2026-11-07T12:00:00Z").unwrap().into(), Zone::Named(chrono_tz::Tz::UTC), (1320, 420)).is_none());
        let work = (540, 1020);
        assert!(window_next_start(DateTime::parse_from_rfc3339("2026-11-07T12:00:00Z").unwrap().into(), Zone::Named(chrono_tz::Tz::UTC), work).is_none());
        assert_eq!(
            window_next_start(DateTime::parse_from_rfc3339("2026-11-07T08:00:00Z").unwrap().into(), Zone::Named(chrono_tz::Tz::UTC), work).unwrap().to_rfc3339(),
            "2026-11-07T09:00:00+00:00"
        );
        assert_eq!(
            window_next_start(DateTime::parse_from_rfc3339("2026-11-07T18:00:00Z").unwrap().into(), Zone::Named(chrono_tz::Tz::UTC), work).unwrap().to_rfc3339(),
            "2026-11-08T09:00:00+00:00"
        );
    }

    /// A poll mark survives a hiccuping event store (#438): transient
    /// failures retry, then a loud error instead of a silent drop.
    #[tokio::test]
    async fn poll_mark_emit_retries_transient_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Fail twice, then succeed: three attempts, Ok.
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let r = crate::kernel::Kernel::emit_poll_mark(|| {
            let c = c.clone();
            async move {
                if c.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(anyhow::anyhow!("the store hiccuped"))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(r.is_ok(), "the mark never landed: {r:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "transient failures did not retry");
        // Always failing: three attempts, then the error.
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let r = crate::kernel::Kernel::emit_poll_mark(|| {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::anyhow!("the store is down"))
            }
        })
        .await;
        assert!(r.is_err(), "a dead store reported Ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "a dead store did not get every attempt");
        // Succeeding at once: one attempt, no retry.
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let r = crate::kernel::Kernel::emit_poll_mark(|| {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await;
        assert!(r.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a healthy store was retried");
    }

    #[test]
    fn commitment_due_for_wake_includes_overdue() {
        let now: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-11-24T12:00:00Z").unwrap().into();
        let overdue = now - chrono::Duration::hours(3);
        let due_soon = now + chrono::Duration::hours(6);
        let due_later = now + chrono::Duration::hours(30);
        assert!(commitment_due_for_wake(overdue, now), "overdue commitment must wake");
        assert!(commitment_due_for_wake(due_soon, now), "commitment within 24h must wake");
        assert!(!commitment_due_for_wake(due_later, now), "commitment > 24h away should not wake yet");
    }

    /// One review for each time a commitment is due: a day before it that
    /// crosses the person's midnight wakes one review, not one on each side.
    #[test]
    fn a_commitment_wakes_one_review_for_each_time_it_is_due() {
        use crate::log::Event;
        use serde_json::json;
        let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().to_utc();
        let ev = |seq, t: &str, v: Value| Event { seq, at: at(t), actor: "kernel".into(), ev: serde_json::from_value(v).unwrap() };
        let utc = Zone::Named(chrono_tz::Tz::UTC);
        let mut s = crate::state::State::default();
        s.apply(&ev(
            1,
            "2026-11-24T08:00:00Z",
            json!({ "kind": "commitment_recorded", "id": "cm1", "person": "alice", "who": "Dana", "what": "the deck", "by": "2026-11-25T09:00:00Z" }),
        ));
        assert_eq!(commitment_to_wake(&s, "alice", utc, at("2026-11-24T22:00:00Z")).as_deref(), Some("cm1"), "a commitment due within the day woke nothing");
        s.apply(&ev(2, "2026-11-24T22:00:00Z", json!({ "kind": "review_woken", "run": "r1", "task": "t1", "person": "alice", "reason": commitment_reason("cm1") })));
        assert_eq!(commitment_to_wake(&s, "alice", utc, at("2026-11-25T01:00:00Z")), None, "the commitment woke a second review after the person's midnight");
        // Due later now: that time wakes a review of its own.
        s.apply(&ev(3, "2026-11-25T02:00:00Z", json!({ "kind": "commitment_changed", "id": "cm1", "person": "alice", "by": "2026-11-25T20:00:00Z" })));
        assert_eq!(commitment_to_wake(&s, "alice", utc, at("2026-11-25T03:00:00Z")).as_deref(), Some("cm1"), "a new due time woke nothing");
    }
}
