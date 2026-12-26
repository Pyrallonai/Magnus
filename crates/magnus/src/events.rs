//! Every kind of event the log holds. The body of each row is one `Ev`.
//! Secrets never appear here: a secret write records only its name.

mod memory;
mod meta;
mod mission;
mod observation;
mod onboarding;
mod payloads;
mod security;
pub use {memory::*, meta::*, mission::*, observation::*, onboarding::*, payloads::*, security::*};

use crate::tools::Label;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ev {
    KernelBoot {
        version: String,
        pid: u32,
        #[serde(default)]
        instructions: String,
    },
    SecretSet {
        name: String,
    },
    PolicySet {
        layer: String,
        cedar: String,
    },
    /// An admin turned a run module on or off for the organisation (None: back to the config's), for runs that start from then.
    ModuleSet {
        name: String,
        on: Option<bool>,
    },
    /// An admin enabled or disabled a model provider (an adapter).
    ProviderSet {
        id: String,
        enabled: bool,
    },
    /// The release channel the desktop apps of everyone but the owner and testers follow.
    DesktopChannelSet {
        channel: String,
    },
    /// The retired console's session lifetimes: read, and changing nothing.
    ConsoleSettings(ConsoleSettingsPayload),
    /// An admin's draft of a policy layer (None: dropped). Nothing in force changes until it is applied.
    PolicyDrafted {
        layer: String,
        cedar: Option<String>,
    },
    KillSwitch {
        engaged: bool,
    },
    Computer(crate::computer::Change),
    Halt(crate::halts::Change),
    Payment(crate::payments::Change),
    Rule(crate::rules::Change),
    SubAgent(crate::sub_agents::SubAgent),
    Compartment(crate::compartment::Change),
    Envelope(crate::envelope::Change),
    Staged(crate::staging::Change),
    LocalComputer(crate::local::Computer),
    LocalFile(crate::local_files::Change),
    Artifact(crate::artifact::Change),
    #[serde(rename = "team")]
    Shared(crate::shared::Change),
    OutsideAgent(crate::a2a::Change), // an outside agent over A2A (a2a.rs)
    AccountLink(crate::account_links::Change),
    Legal(crate::legal::Change),
    Push(crate::push::Change),
    /// Channel accounts, their conversations and what went out on them (`channels`).
    Channel(crate::channels::Change),
    /// Browser Web Push subscriptions and zero-PII notification deliveries (`web_push`).
    WebPush(crate::web_push::Change),
    Tools(crate::tool_gate::Change),
    Evidence(crate::evidence::Change),  // read-back or result sources (spec rev 147)
    OpenWork(crate::open_work::Change), // work not finished when its run ended (open_work.rs)
    Spend(crate::spend::Change),
    Catalog(crate::catalog_withdrawal::Change),
    Desktop(crate::desktop::Change),
    AdminSetting(crate::admin_app::settings::Change),
    /// A fresh screenshot for a run after a person handed its computer back.
    Handback {
        run: String,
        step: u32,
        #[serde(default)]
        image_b64: String, // content; gone once its task is deleted
    },
    /// Something done in the admin console (audit: who, what, to what, from where, before/after).
    AdminAction(AdminActionPayload),
    /// Lost-reset module rewound context from `from` to `to` with a note (replies remain in log).
    ContextReset(ContextResetPayload),
    /// One verifier call reviewing contract criteria (`criteria`) or work against them (`work`).
    VerifierReply(VerifierReplyPayload),
    /// One model call of the reviewer module: judging a send before it
    /// leaves (`send`), or the completion criteria no code check covers
    /// (`completion`).
    ReviewerReply(ReviewerReplyPayload),
    /// A draft written by a scoped step: the model call saw only these
    /// threads and the person's own words, and the draft's body is what it
    /// wrote. `participants` are the threads' addresses, entitled to what
    /// the draft holds: a send of it to them passes under content provenance (#178).
    DraftScoped(DraftScopedPayload),
    /// The proactive loop woke a review run for the person: why (cadence,
    /// overnight, a task's end (`task {id} done|failed`), an approval
    /// waiting, a schedule coming up, a commitment due), for the loop's
    /// own scheduling (#237).
    ReviewWoken {
        run: String,
        task: String,
        person: String,
        reason: String,
    },
    /// A backup of the log and the vault was written (K10).
    BackupMade {
        file: String,
        through_seq: i64,
        events: usize,
        bytes: usize,
    },
    /// The backup was restored in memory: whether it would restore.
    BackupChecked {
        file: String,
        ok: bool,
        detail: String,
    },
    /// The backups directory was mirrored off host after a backup (#297): whether the copy held, and why not.
    BackupCopied {
        file: String,
        ok: bool,
        detail: String,
    },
    /// Removed content is still in backups kept: rewriting `files` failed
    /// (why, in `detail`). Those have had the removals up to `from` only;
    /// every removal after it, through `through`, is not yet out of them.
    /// Tried again at start and hourly until `BackupsScrubbed` (#195).
    BackupScrubPending {
        from: i64,
        through: i64,
        files: Vec<String>,
        detail: String,
    },
    /// Every backup kept has had the removals through `through`.
    BackupsScrubbed {
        through: i64,
    },
    /// A server update began (or a rollback, to the release before):
    /// running tasks are suspended ("update") until a version is running again.
    UpdateStarted {
        from: String,
        to: String,
        rollback: bool,
    },
    /// The new release started and took over the log.
    UpdateFinished {
        from: String,
        to: String,
    },
    /// The server went back from `from` to `to`, which it runs now;
    /// `from` is not installed again by itself.
    UpdateRolledBack {
        from: String,
        to: String,
        reason: String,
    },
    /// A release was found and not installed: the server stays as it is.
    UpdateFailed {
        to: String,
        reason: String,
    },
    /// The owner added one of the person's apps (an MCP server).
    ConnectorAdded {
        connector: crate::config::Connector,
    },
    ConnectorRemoved {
        name: String,
    },
    /// The owner set (or cleared) the organisation's registration with a
    /// provider; its client ID and secret are in the vault, not here.
    RegistrationSet {
        provider: String,
        set: bool,
    },
    /// An admin turned one of the organisation's apps on or off, or set who
    /// may use it (admin console spec, Security › Connectors and
    /// credentials). `access_groups` and `blocked_groups` None keep the app's own.
    ConnectorSettings(ConnectorSettingsPayload),
    /// The organisation's credential for an app (its key) was set, or
    /// revoked. The value is in the vault, never here.
    CredentialSet {
        connector: String,
        set: bool,
    },
    /// One of an app's tools classed, at its connect or by the owner (None: not offered).
    ToolClassified {
        connector: String,
        tool: String,
        risk: Option<String>,
    },
    /// The escalation module moved a lost run to a stronger model.
    Escalated {
        run: String,
        adapter: String,
        model: String,
        signal: String,
    },
    /// The kill switch sealed the vault (B11): OAuth sign-ins taken out to be
    /// revoked at their providers, and the secrets kept sealed (API keys and
    /// app secrets, which only their provider's console can revoke). Names only.
    VaultSealed {
        revoking: Vec<String>,
        kept: Vec<String>,
    },
    /// What the provider said when asked to revoke one sign-in.
    SecretRevoked {
        name: String,
        adapter: String,
        at_provider: bool,
        detail: String,
    },
    /// The identity provider's account a person is: bound at their first
    /// sign-in through it (`subject` its `sub`), or cleared by the owner
    /// (`None`) so the next sign-in binds again.
    SubjectBound {
        person: String,
        subject: Option<String>,
    },
    /// The groups and roles the identity provider gave a person at sign-in
    /// (where the owner named those claims); they replace the config's.
    RightsFromProvider(RightsFromProviderPayload),
    /// The owner set whether people's data is private from the admin
    /// (owner's ruling 14): by default it is the organisation's.
    DataAccessSet {
        private: bool,
    },
    /// The admin read a person's data (`what`: tasks, chats, files, memory).
    PersonDataRead(PersonDataReadPayload),
    /// Root deleted a person's data (admin console spec, Users › Delete):
    /// their tasks, runs, conversations, files, memory, schedules and inbox
    /// leave the server's state; their content leaves the store (the
    /// `Removed` before it names what), and their sign-ins the vault.
    PersonErased {
        person: String,
    },
    /// The owner set a person's roles in Settings; they replace the config's
    /// unless the identity provider names the person's roles.
    RolesSet {
        person: String,
        roles: Vec<String>,
    },
    /// A person changed their own settings (notifications, privacy); the
    /// keys given replace those before.
    PreferencesSet {
        person: String,
        prefs: Value,
    },
    /// A person deleted entries from a thread: views leave them out; the log keeps them.
    ChatHidden {
        person: String,
        thread: String,
        entries: Vec<String>,
    },
    /// The person's reaction to one of Magnus's messages in their thread
    /// (behavior spec, Per-user relationship): `great` ("that was great"),
    /// `annoying` ("that was annoying"), or none, taken back. The latest
    /// counts. It names the message, not its words.
    Reacted(ReactedPayload),
    /// Magnus advised one thing and the person decided otherwise: its
    /// position and their decision, recorded by Magnus in a run of theirs
    /// (`disagreement`).
    DisagreementRecorded(DisagreementRecordedPayload),
    /// How a disagreement turned out, recorded later.
    DisagreementOutcome(DisagreementOutcomePayload),
    /// A person branched a thread at an entry: a new thread starts with the
    /// conversation up to there, as it was then.
    ThreadBranched(ThreadBranchedPayload),
    /// A person connected one of the organisation's apps with their own
    /// account (connectors spec, Lifecycle and audit). The tokens are in
    /// the vault, never here; `account` is whom the app says they are.
    AppConnected {
        app: String,
        person: String,
        #[serde(default)]
        account: Option<String>,
    },
    /// A person's connection to an app ended: Disconnect, or the person
    /// removed. `at_provider`: the app revoked the sign-in itself; else
    /// `detail` says why not, and the tokens are deleted here all the same.
    AppDisconnected {
        app: String,
        person: String,
        at_provider: bool,
        detail: String,
    },
    /// A person signed in from an app. The token itself is never logged.
    SignedIn {
        person: String,
        session: String,
        client: String,
    },
    SignedOut {
        person: String,
        session: String,
    },
    /// A person's password changed: `how` is "settings" (they gave the
    /// current one) or "reset" (an emailed recovery link). Never the password.
    PasswordChanged {
        person: String,
        how: String,
    },
    /// The person opened the app's home: what the feed showed them
    /// then is seen, so the next open starts here (#367).
    HomeOpened {
        person: String,
    },
    /// A computer was paired and Cloudflare signed its certificate. The
    /// certificate and its key are not here; the key never was.
    DevicePaired {
        person: String,
        device: String,
        name: String,
    },
    /// A paired computer was revoked: its certificate no longer opens the
    /// public name, and its sessions were ended. `by` is who revoked it.
    DeviceRevoked {
        person: String,
        device: String,
        by: String,
    },
    /// The identity provider, or an admin, turned a person off: their apps
    /// answer no calls for them until they sign in again.
    PersonTurnedOff {
        person: String,
        why: String,
    },
    /// A recurring task a person set up (or accepted from the agent's proposal).
    ScheduleSet {
        id: String,
        person: String,
        #[serde(default)]
        text: String,
        /// Minutes between runs, or None with `daily_at`.
        #[serde(default)]
        every_minutes: Option<u32>,
        /// "HH:MM" for a daily run, in its person's time zone (the server's when they set none).
        #[serde(default)]
        daily_at: Option<String>,
        /// Each run's limits, when they are tighter than the server's.
        #[serde(default)]
        budget: Option<crate::config::Budget>,
        /// The chat card the person confirmed to create it.
        #[serde(default)]
        card: Option<String>,
        #[serde(default)]
        label: Option<Label>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        until: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        max_runs: Option<u32>,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        thread: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quarantine_schema: Option<Value>,
        /// System background schedule (e.g. Heartbeat): never posts to chat and stays silent unless the person is needed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        system: bool,
    },
    ScheduleSkipped {
        id: String,
        task: String,
        reason: String,
    },
    /// A schedule is over: it reached its end or its run count, or one of its own runs ended it.
    ScheduleEnded(ScheduleEndedPayload),
    /// A schedule stopped starting runs after too many failed in a row,
    /// until its person resumes it.
    SchedulePaused(SchedulePausedPayload),
    /// When a schedule runs and when it ends, changed by its person (or the
    /// owner or an admin); what each run does stays.
    ScheduleChanged(ScheduleChangedPayload),
    ScheduleAccountsSet(ScheduleAccountsSetPayload),
    ScheduleResumed(ScheduleResumedPayload),
    /// The person declined a card proposed in chat (a schedule or a
    /// suggestion), with their reason (none in logs from before #253).
    CardDeclined(CardDeclinedPayload),
    /// The person answered "Not now" to a card proposed in chat.
    CardDeferred {
        card: String,
        #[serde(default)]
        person: Option<String>,
    },
    /// The person accepted a suggestion with no timing: it started this task.
    CardAccepted {
        card: String,
        person: String,
        task: String,
    },
    ScheduleRemoved(ScheduleRemovedPayload),
    /// A person's standing authority over a category of their own work
    /// (behavior spec, Standing authority; #235): set when they chose
    /// "Handle things like this" on a task proposal, or accepted a grant
    /// card Magnus put to them. An edit sets it again with the same id.
    /// `cedar` is the policy the kernel wrote from these fields: what it
    /// covers in the tasks started under it.
    GrantSet(GrantSetPayload),
    /// The person revoked a grant: it covers nothing from now on.
    GrantRevoked {
        id: String,
        person: String,
    },
    /// An action a policy asked about went ahead under a grant.
    GrantUsed(GrantUsedPayload),
    /// Something the person or Magnus said they would do (behavior spec,
    /// the commitment ledger; #236), recognised by Magnus in a run of the
    /// person's: `who` (`person` or `magnus`) will do `what`, for `to`, by
    /// `by` (a date or a time). `quote` is the words it was recognised
    /// from, found verbatim in the person's own words of the run or in the
    /// result of a call it read (`source`). `label` is the run's taint.
    CommitmentRecorded(CommitmentRecordedPayload),
    /// A commitment corrected (its words, for whom, by when) or its status
    /// changed (`open`, `done`, `released`), by the person or by Magnus.
    /// What is given replaces what it had; an empty `to` or `by` clears it.
    CommitmentChanged(CommitmentChangedPayload),
    /// The person removed a commitment; the content of its events is
    /// deleted with a `removed` event that follows.
    CommitmentRemoved {
        id: String,
        person: String,
    },
    /// A due schedule could not start its task.
    ScheduleFailed {
        id: String,
        reason: String,
    },
    ScheduleFired {
        id: String,
        task: String,
    },
    /// The model new tasks run on, chosen by the owner.
    ModelSet {
        adapter: String,
        model: String,
    },
    /// Retired (spec rev 140: definitions are screened, `Tools`): a tool
    /// definition pinned by hash, `approved` once the owner reviewed its text.
    ToolPinned(ToolPinnedPayload),
    /// Retired as `ToolPinned` is: a definition changed, awaiting review.
    ToolChanged(ToolChangedPayload),
    TaskCreated {
        task: String,
        run: String,
        person: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        attachments: Vec<Value>,
        config: RunConfig,
        #[serde(default)]
        experiment: Option<ExperimentTag>,
        /// Where in chat it comes from: a chat turn, or a task started there.
        #[serde(default)]
        chat: Option<ChatOrigin>,
        /// Starting taint (from chat turn/proposal; person's own words carry none).
        #[serde(default)]
        label: Option<Label>,
        #[serde(default)]
        explicit_label: bool,
        /// A short title the model wrote when it started the task.
        #[serde(default)]
        title: Option<String>,
        /// Library files the person gave this task or message (uploads).
        #[serde(default)]
        files: Vec<String>,
        /// The project it started in.
        #[serde(default)]
        project: Option<ProjectContext>,
        /// The scope the person confirmed for the schedule that started it.
        #[serde(default)]
        scope: Option<String>,
        /// The grant it runs under (#235): its policy asks within the
        /// grant go ahead without asking.
        #[serde(default)]
        grant: Option<String>,
    },
    /// A file the person added: to the library, a project, or a chat
    /// message. Its content is private data, never instructions.
    FileUploaded(FileUploadedPayload),
    /// A project was made or changed by its person: its name and the
    /// instructions that apply to everything in it. Only the person writes
    /// these (I1); no tool does.
    ProjectSet(ProjectSetPayload),
    /// The person moved a task, chat thread, schedule or file into a
    /// project, or out of one (`project` None).
    Moved {
        item: String,
        #[serde(default)]
        project: Option<String>,
    },
    /// The person shared a project of theirs in place: from now it is the
    /// shared project `workspace` while they are in it, and its chats from
    /// before stay theirs alone, shown with it (2026-11-28-sharing-in-place).
    ProjectShared {
        id: String,
        person: String,
        workspace: String,
    },
    ModelCall {
        run: String,
        step: u32,
        attempt: u32,
        context: ContextRef,
    },
    ModelReply(ModelReplyPayload),
    ModelError(ModelErrorPayload),
    /// Text the loop shows the model after a step (a malformed reply, a
    /// verification failure without a tool call to answer).
    Notice {
        run: String,
        step: u32,
        #[serde(default)]
        text: String,
    },
    /// Recorded before an external call (intent first).
    Intent(IntentPayload),
    /// A boundary decision, with the stage and rule that produced it (E4).
    Decision(DecisionPayload),
    /// The result of a tool call as the model will see it, already redacted.
    ToolResult {
        run: String,
        call_id: String,
        #[serde(default)]
        key: Option<String>,
        status: String,
        #[serde(default)]
        text: String,
        is_error: bool,
        label: Label,
        #[serde(default)]
        data: Option<Value>,
        /// The apps the content came from, for the audience rule.
        #[serde(default)]
        sources: Vec<String>,
        /// The result of a contract check: compared by the kernel, never
        /// given to the model as content, so it taints nothing.
        #[serde(default)]
        check: bool,
    },
    Contract(ContractPayload),
    /// Retired with contracts (spec rev 147): read in old logs only.
    WorkStarted {
        run: String,
    },
    /// Retired with contracts (spec rev 147): read in old logs only.
    ContractFrozen {
        run: String,
        version: u32,
    },
    /// The agent's plan (K36): ordered units, each with an id, a goal and
    /// when it is done. A revision is a new version.
    Plan {
        run: String,
        version: u32,
        #[serde(default)]
        plan: Value,
    },
    Verification(VerificationPayload),
    Suspended {
        run: String,
        reason: String,
        #[serde(default)]
        item: Option<String>,
    },
    Resumed {
        run: String,
    },
    Completed {
        run: String,
        #[serde(default)]
        summary: String,
        /// Fixed components the agent composed to show the outcome (U8).
        #[serde(default)]
        view: Option<Value>,
        /// The outcome written for listening, read aloud on request (U8).
        #[serde(default)]
        spoken: Option<String>,
    },
    Failed {
        run: String,
        #[serde(default)]
        reason: String,
        by: String,
    },
    Cancelled {
        run: String,
        /// How it was done: "button", "conversation" or "console" (#267).
        /// None: automatic, or logged before then.
        #[serde(default)]
        source: Option<String>,
        /// The chat run that did it, when by conversation.
        #[serde(default)]
        turn: Option<String>,
    },
    Item {
        id: String,
        item_kind: String,
        task: Option<String>,
        run: Option<String>,
        /// The person the run acts for, or the owner for system items.
        person: String,
        #[serde(default)]
        summary: String,
        #[serde(default)]
        details: Value,
    },
    ItemResolved {
        id: String,
        decision: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        text: Option<String>,
    },
    /// The app presented an inbox item to its person (#367): when it
    /// was first seen, for opened-tracking.
    ItemOpened {
        id: String,
    },
    /// A watched read answered: these item ids were seen for the
    /// person's app tool, becoming the newest of its two-answer
    /// window (#369, #409). `full` tells whole answers from history:
    /// events before #411 hold fresh-only ids after the seed, and
    /// replay unions those onto the newest entry instead (#415).
    WatchedSeen(WatchedSeenPayload),
    /// A scheduled poll of a watched read started (#406): the poll
    /// clock for the person's app tool restarts here.
    WatchPolled {
        person: String,
        app: String,
        tool: String,
    },
    Approval(ApprovalPayload),
    ApprovalUsed {
        id: String,
        run: String,
        call_id: String,
    },
    Wait {
        run: String,
        until: chrono::DateTime<chrono::Utc>,
    },
    BudgetExtended {
        run: String,
        budget: crate::config::Budget,
    },
    /// A file the agent delivered to the person from its workspace (K19).
    Output(OutputPayload),
    /// A conformance suite run for an adapter version.
    AdapterVerified(AdapterVerifiedPayload),
    /// One itemized change to the agent's playbook (I2), made through the
    /// boundary like a memory write and labeled with the writing run's taint.
    Playbook(PlaybookPayload),
    /// The person's verdict on an outcome (a task's, or a chat answer's):
    /// right, partly or wrong, with an optional note. The latest counts.
    Verdict(VerdictPayload),
    /// A grader's verdict on a run, recorded by the evaluation runner (V2).
    Graded(GradedPayload),
    Memory(MemoryPayload),
    /// One model call of the memory pass after a chat turn or a run ended.
    MemoryPass(MemoryPassPayload),
    /// An entry joins the company knowledge base (M1-M4). `readers` are
    /// clauses that must all be met, each by any one of its principals
    /// (`person:<id>`, `group:<id>`); none means everyone. `integrity` is
    /// `company`, `verified` or `untrusted`; `source` keeps where it came
    /// from (citations, file, app, or the entry a value was extracted from).
    /// A version of a document in the org context bundle (OKF v0.2, the
    /// Magnus profile; `bundle.rs`). Its frontmatter and body are content:
    /// the log keeps what the kernel needs to find and guard it.
    BundleWritten(BundleWrittenPayload),
    /// An admin removed an org document from the bundle (admin console
    /// spec, Knowledge). Its versions stay in the log, to roll back to.
    BundleRemoved {
        path: String,
    },
    KnowledgeAdded {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        text: String,
        readers: Vec<Vec<String>>,
        integrity: String,
        /// What it came from, with its citations' quotes: content.
        #[serde(default)]
        source: Value,
        author: String,
        run: Option<String>,
        /// How the kernel checked its citations, with the evidence.
        #[serde(default)]
        verification: Option<Value>,
        /// A typed value (number, boolean or one of named options).
        #[serde(default)]
        value: Option<Value>,
    },
    /// A person with the role made an entry a company fact, from an inbox
    /// card; its source stays attached.
    KnowledgeEndorsed {
        id: String,
        by: String,
        item: Option<String>,
        note: Option<String>,
    },
    /// A reader widened who may read an entry (share, #299): the new
    /// readers, and who shared it.
    KnowledgeShared {
        id: String,
        readers: Vec<Vec<String>>,
        by: String,
    },
    /// The writer of an org document shared it (#299): principals added
    /// to who may see it, or everyone, and who shared it.
    BundleShared(BundleSharedPayload),
    /// One model call with no tools that read an entry's sources for a typed value.
    KnowledgeExtraction(KnowledgeExtractionPayload),
    /// An answer written for listening, by a model call with no tools, when
    /// the person first asked to hear it.
    SpokenWritten(SpokenWrittenPayload),
    MemoryForgotten {
        id: String,
    },
    Trashed {
        item: String,
        person: String,
    },
    Restored {
        item: String,
    },
    Removed {
        item: String,
        seqs: Vec<i64>,
    },
    QueryGateRecorded(QueryGatePayload),
    SafetyBlocked(SafetyBlockedPayload),
    TeamMission(MissionEvent),
    MemorySuperseded(MemorySupersededPayload),
    MemoryArchived(MemoryArchivedPayload),
    /// Durable per-person sequence watermark committed after memory extraction.
    MemoryWatermark(MemoryWatermarkPayload),
    PrefetchRecorded(PrefetchRecordedPayload),
    /// The onboarding (`onboarding`): the welcome conversation, and the facts Magnus noticed with the person's answers.
    WelcomeOpened(WelcomeOpenedPayload),
    FactNoticed(FactNoticedPayload),
    NoticedKept(NoticedKeptPayload),
    NoticedWrong(NoticedWrongPayload),
    /// How the person works, proposed from their calendar and settings (`onboarding::schedule`).
    ScheduleNoticed(ScheduleNoticedPayload),
    /// The reasoning level chosen for a run left on Auto (`run::auto_reasoning`).
    ReasoningChosen(ReasoningChosenPayload),
    /// Compiled workflow save/delete/schedule binding and execution checkpoints.
    Workflow(crate::workflow::Change),
    /// Connection generation, credential rotation, default-selector revision and disconnect tombstone.
    ConnectionChanged(ConnectionChangedPayload),
    /// Kernel-owned observation feed advance with scoped cursor and gaps.
    FeedAdvanced(FeedAdvancedPayload),
    /// Durable wait registrations, delivery batches, leases, and settlements.
    Attention(crate::attention::Change),
}

#[path = "events_content.rs"]
mod content;
pub use content::{content_fields, CONTENT};

#[cfg(test)]
#[path = "events_replay_test.rs"]
mod replay_test;

#[cfg(test)]
#[path = "events_content_test.rs"]
mod content_test;
