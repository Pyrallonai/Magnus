//! Openers (behavior spec, Suggestions and proposals: "at cold start, and
//! for each newly connected app, Magnus looks at what it may see and
//! proposes two or three things it could take over"; behavior.md step 4,
//! #255). Magnus starts a run itself: its welcome, and an app's opener.
//!
//! The welcome (2026-11-28-learn-about-you, 2026-11-28-when-the-welcome-opens;
//! `onboarding`) opens once ever, at the first of: a sign-in at the cold
//! start (the person has nothing here yet) with a mail or calendar app
//! connected; the first connection of a mail or calendar app at the cold
//! start, in place of that app's ideas in Explore; the onboarding's Finish
//! setup. It is a chat turn of Magnus's own in the person's main
//! conversation, whose suggestions are its cards and Explore's ideas at
//! once, and after it discovery.
//!
//! Any other first connection of an app opens no conversation (2026-11-21-ideas-go-to-explore;
//! owner: "Put them in Explore, no new threads"). It runs as Magnus's own
//! background work, as a review does, under the review's instructions and
//! its text (`instructions/opener-app.md`). Its `suggest` calls are
//! `suggestion` items, shown in the For you section of the person's Explore
//! page, and once it ends the person gets one notice that ideas are there
//! (`tell_ideas`). Each opener starts once ever (a derived id), off the request
//! that caused it, and not while the kill switch is on. A conversation an
//! opener opened before 2026-11-21 still reads as one (`Opener`, `title`).

use crate::chat::derived;
use crate::events::Opener;
use crate::kernel::Kernel;
use crate::start::{Given, Origin, Start};
use serde_json::json;
use std::sync::Arc;

/// One opener starts at a time, so two sign-ins at once start one.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether `person` has a Magnus chat to open in: a workspace's sign-in has
/// none of its own.
fn has_chat(person: &str) -> bool {
    !crate::shared::sign_in::is_workspace_owner(person)
}

/// What a conversation Magnus opened is called: the welcome is the main
/// thread; one opened before the welcome is called by why it was opened.
pub fn thread_title(s: &crate::state::State, t: &crate::state::Task, o: &Opener) -> String {
    match crate::onboarding::is_welcome_task(s, t) {
        true => crate::onboarding::MAIN_THREAD.into(),
        false => title(o),
    }
}

/// What a conversation an opener opened before 2026-11-21 is called, and
/// an opener's run is named in the run inspector.
pub fn title(o: &Opener) -> String {
    match o.app_title.as_deref().or(o.app.as_deref()) {
        Some(app) => format!("What I could take over in {app}"),
        None => "What I could take over".into(),
    }
}

impl Kernel {
    /// After a sign-in: the welcome, at the person's cold start (they have
    /// nothing here yet) with a mail or calendar app connected, and a
    /// discovery that is due.
    pub fn open_after_sign_in(self: &Arc<Self>, person: &str) {
        self.discover_if_due(person, crate::onboarding::Trigger::SignIn);
        if self.welcome_due(person) && self.has_mail_or_calendar(person) {
            self.open(person, None);
        }
    }

    /// After an app is connected. Any app's connection starts a discovery
    /// (or that app's own reading) that is due, at once, so what it notices
    /// arrives while the person goes through the onboarding. The first
    /// connection of a mail or calendar app, never a reconnection, opens
    /// the welcome at the cold start, in place of ideas in Explore.
    pub fn open_after_connect(self: &Arc<Self>, person: &str, app: &str) {
        if !has_chat(person) {
            return;
        }
        let first = self.read(|s| s.apps.connections(person, app)) == Some(1);
        self.discover_if_due(person, crate::onboarding::Trigger::Connected(app));
        if crate::onboarding::is_mail_or_calendar(app) && first && self.welcome_due(person) {
            return self.open(person, None);
        }
        if first {
            self.open(person, Some(app));
        }
    }

    /// The onboarding's Finish setup: the welcome, if it is not open yet,
    /// whatever is connected.
    pub fn open_welcome_on_request(self: &Arc<Self>, person: &str) {
        if has_chat(person) {
            self.open(person, None);
        }
    }

    /// Whether a sign-in or a connection opens the welcome: not opened yet,
    /// and the person has nothing here yet.
    fn welcome_due(&self, person: &str) -> bool {
        self.read(|s| s.onboarding.welcome(person).is_none() && crate::onboarding::is_cold(s, person))
    }

    /// Start it in the background: the sign-in or the connection does not
    /// wait for the model.
    fn open(self: &Arc<Self>, person: &str, app: Option<&str>) {
        if !self.cfg.proposals.openers || self.read(|s| s.vault.kill_switch()) {
            return;
        }
        let (k, person, app) = (self.clone(), person.to_string(), app.map(String::from));
        tokio::spawn(async move {
            match k.start_opener(&person, app.as_deref()).await {
                Err(e) if !crate::halts::is_refusal(&e) => tracing::warn!("could not start an opener for {person}: {e:#}"),
                _ => {}
            }
        });
    }

    async fn start_opener(self: &Arc<Self>, person: &str, app: Option<&str>) -> anyhow::Result<()> {
        let key = match app {
            Some(a) => format!("opener:{person}:app:{a}"),
            None => crate::onboarding::cold_start_key(person),
        };
        let (task, run) = (derived("task", &key), derived("run", &key));
        let _one = STARTING.lock().await;
        // Started before, even if the conversation it opened before
        // 2026-11-21 was deleted since.
        if self.read(|s| s.tasks.contains_key(&task) || s.openers.contains(&(person.to_string(), task.clone()))) {
            return Ok(());
        }
        // The welcome conversation.
        let Some(app) = app else { return self.open_welcome(person, task, run).await };
        let app_title = self.all_connectors().into_iter().find(|(c, _)| c.name == app).and_then(|(c, _)| c.title).unwrap_or_else(|| crate::connectors::title(app));
        let text = format!("Connected app available: {app_title}.");
        let title = title(&Opener { app: Some(app.to_string()), app_title: Some(app_title) });
        // Magnus's own background work, as a review is: no conversation.
        let given = Given { ids: Some((task, run)), title: Some(title), ..Default::default() };
        self.start(Start::new(person, text, Origin::Background).given(given)).await?;
        Ok(())
    }

    /// After Magnus's own background work ends (an opener or a review):
    /// one notice when it left ideas in Explore, however many, and none
    /// when it left none. Sent once for a run, whichever end calls it.
    pub(crate) async fn tell_ideas(&self, run: &str) -> anyhow::Result<()> {
        let Some((person, n)) = self.read(|s| {
            let r = s.runs.get(run).filter(|_| crate::run::kind::RunKind::of(s, run) == crate::run::kind::RunKind::Review)?;
            let discovery_active = s.runs.values().any(|dr| dr.person == r.person && !dr.status.terminal() && crate::onboarding::is_discovery(dr));
            if discovery_active {
                return None;
            }
            let told = s.inbox.items().values().any(|i| i.person == r.person && i.details["reason"] == IDEAS && i.details["run"] == run);
            let n = s.inbox.items().values().filter(|i| i.kind == "suggestion" && i.resolution.is_none() && i.run.as_deref() == Some(run)).count();
            (!told && n > 0).then(|| (r.person.clone(), n))
        }) else {
            return Ok(());
        };
        let summary = if n == 1 { "Magnus has an idea for you in Explore".to_string() } else { format!("Magnus has {n} ideas for you in Explore") };
        // The kernel's own notice, of no task: what a background run leaves
        // in front of its person is only what it made (`background_work`).
        let notice = self.notice_to(None, None, person, summary, json!({ "reason": IDEAS, "run": run, "ideas": n }));
        self.emit("kernel", notice).await?;
        Ok(())
    }

    /// On-demand Explore scan: starts a fresh background `Review` run for
    /// `person` that reads their connected apps and leaves `suggestion` items
    /// in Explore's For you (opening no conversation). Returns `Ok(false)` if
    /// the kill switch is on or a review scan is already running for `person`.
    pub async fn scan_for_ideas(self: &Arc<Self>, person: &str) -> anyhow::Result<bool> {
        if self.read(|s| s.vault.kill_switch()) {
            return Ok(false);
        }
        let _one = STARTING.lock().await;
        let already_running = self.read(|s| {
            s.runs.values().any(|r| r.person == person && r.status == crate::state::Status::Running && crate::run::kind::RunKind::of(s, &r.id) == crate::run::kind::RunKind::Review)
        });
        if already_running {
            return Ok(false);
        }
        let title = title(&Opener { app: None, app_title: None });
        let given = Given { title: Some(title), ..Default::default() };
        self.start(Start::new(person, "Background discovery window for connected apps.", Origin::Background).given(given)).await?;
        Ok(true)
    }
}

/// A notice's reason when ideas are waiting in Explore.
pub const IDEAS: &str = "ideas";
