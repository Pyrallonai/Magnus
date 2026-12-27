# 2026-12-27 — 10x end-to-end autonomy architecture

## Context
As of commit `d301576`, Magnus has a complete, invariant-verified autonomous kernel:
- Rust event-sourced kernel (`crates/magnus`) over Postgres with checked batch writes, durable `FeedAdvanced` / `WaitChanged` / `DeliveryBatch` / `DeliveryLease` / `DeliverySettled` / `EffectReservation` / `DispatchAttempted` records, and full replay/erasure support.
- Single neutral identity (`Magnus owns judgment; the kernel owns facts, authority, evidence, resources, and survival`) with zero developer-authored reasoning scripts, semantic pre-triage, or tone rubrics.
- Per-person KVM computers (`crates/computerd`), encrypted credential vault (`ChaCha20-Poly1305`), Cedar policy engine, Rule-of-Two boundary, and privacy-preserving shared projects where each collaborator's own Magnus runs under only their own authority.
- Verified end-to-end on Strix Beta (`132/132` invariant and evidence tests passing, including real KVM microVMs and live desktop Chromium flows).

Despite this foundation, six structural bottlenecks prevent Magnus from delivering a **10× step-change in end-to-end autonomous completion without human intervention**:
1. **Binary pre-approval stalls:** External writes after untrusted input require synchronous human approval even for bounded, routine, reversible work.
2. **Uncertified connector sync and strict negative proofs:** Mail connectors (`gmail`, `outlook`) currently start uncertified for strict absence guarantees (`unless_reply` / `before_dispatch`), and most connectors still rely on polling rather than push-first delta sync.
3. **Fragile GUI-only browser execution:** Pixel-and-click loops burn turns, break on layout shifts, and struggle with session expiry or MFA compared to hybrid accessibility-tree + network + durable-session control.
4. **Sequential single-branch execution:** Long-running multi-day objectives cannot yet fan out independent, budget-bounded branches concurrently while one dependency waits.
5. **Human-mediated cross-person lookups:** Cross-department requests still require manual `@`-mentions and Slack/chat tag instead of policy-governed agent-to-agent handoffs across personal compartments.
6. **Chat-centric product surface and missing autonomy telemetry:** A chat-first surface encourages prompt-by-prompt micromanagement, and releases are not yet gated on real-world End-to-End Autonomous Completion Rate (ECR).

## Decision
Adopt a five-phase architecture to 10× Magnus's end-to-end autonomy while strictly preserving the Prime Directive and all eight security invariants:

1. **Earned, blast-radius-tiered authority with delayed undo dispatch (`staging/`, `policy/`, `boundary/`):**
   - Extend Cedar standing mandates to express deterministic, kernel-enforced authority envelopes scoped by connector, destination pattern, risk class, and spend cap.
   - Introduce **delayed dispatch with cancel/edit grace windows** for medium-risk external actions under a standing mandate: the kernel commits a fenced `EffectReservation`, notifies quietly with a one-click Cancel/Edit handle, and dispatches automatically if untouched when the grace window elapses.
   - Surface **evidence-backed trust promotion proposals** derived purely from recorded approval/edit history in the event log (never auto-granted without explicit human confirmation).

2. **Certified native delta sync, strict coverage proofs, and runtime artifact verification (`observation/`, `connectors/`, `evidence/`):**
   - Certify Gmail (`historyId`) and Microsoft Graph (`deltaLink`) adapters for push-first gap-free delta synchronization, enabling strict `CoverageProofV1` negative proofs (`unless_reply` / `before_dispatch`) per adapter version once positive, negative, gap, pagination, and race suites pass.
   - Attach deterministic runtime verification facts to produced artifacts (spreadsheet formula-error scans via `ironcalc`, rendered PDF/presentation visual page checks, code test exit statuses, provider read-back IDs) without adding a semantic LLM judge.

3. **Hybrid computer + browser execution and agent-authored local skills (`sandbox/`, `crates/computerd/`, `browser/`):**
   - Upgrade browser tooling to combine accessibility-tree node handles, visual screenshots, direct network payload inspection, and workspace file download/upload primitives.
   - Maintain durable encrypted browser sessions with vault-backed credential/TOTP/passkey fill inside the boundary, interrupting the person only for hardware/biometric/SMS gates via a 10-second takeover card that resumes the exact in-flight attempt.
   - Allow Magnus to author, test, version, and invoke deterministic reusable scripts on its own computer for recurring multi-step workflows (strictly user/agent-owned per person, never developer-prescribed defaults).

4. **Multi-branch objective execution and policy-governed peer-to-peer handoffs (`open_work/`, `run/`, `shared/`):**
   - Allow a durable `open_work` item to spawn concurrent, isolated, budget-bounded child runs inheriting unattended classification, lineage spend caps, audience, and notification limits, converging back onto the parent via durable events.
   - Enable structured, policy-governed **peer-to-peer Magnus requests** across members of a shared project: the recipient's Magnus executes strictly under the recipient's own permissions and vault, passes outbound screening before returning only the safe answer, and never transfers credentials or raw private records across compartments.

5. **Outcome-first surface, 5-second cross-channel unblock loop, and ECR benchmark gating (`desktop/ui/`, `channels/`, `tests/`):**
   - Elevate three outcome-oriented views alongside instant chat: **Done for you** (verified deliverables + undo handles), **In flight** (multi-day objectives + live branches + next wake), and **Needs 1 decision** (high-signal approvals and 10-second takeovers).
   - Deliver actionable one-tap decision cards over Slack, Telegram, email, and mobile/desktop notifications so a blocked branch resumes in seconds.
   - Establish a Strix Beta End-to-End Autonomous Completion Rate (ECR) benchmark suite measuring autonomous completion rate, human intervention minutes per job, false-stop rate, and cost per verified outcome.

## Alternatives Considered and Rejected
- **Lowering or removing Rule-of-Two / taint checks globally:** Rejected. Blindly trusting untrusted web/email input for arbitrary external sends creates prompt-injection exfiltration risk. Blast-radius standing mandates + delayed undo windows + cryptographic destination binding reduce human friction without weakening compartment safety.
- **Adding a hidden planner, supervisor agent, or LLM quality-judge pass:** Rejected under the Prime Directive. Extra hidden reasoning passes prescribe cognition, multiply latency and token cost, and hide real runtime gaps behind fragile prompt prose. Verification must use deterministic runtime facts and read-backs.
- **Building a separate workflow engine or secondary state database:** Rejected. The existing Postgres event log, checked batch writer, and `open_work` / `attention` / `staging` projections already provide crash-safe, auditable, erasable durability in one system.
- **Sharing a single company-wide agent with unioned credentials:** Rejected. Preserving one Magnus per person with strict compartment isolation and outbound screening is Magnus's core security and enterprise-adoption moat.

## Consequences
- **Positive:** Dramatically higher end-to-end completion without human babysitting, 5–10× fewer browser turns on SaaS/ERP portals, true set-and-forget conditional follow-ups, autonomous cross-department resolution without data leaks, and objective regression tracking via ECR.
- **Trade-offs & Risks:** Delayed undo windows require clear user expectations around grace periods and cancellation semantics; certified delta sync requires ongoing provider-contract regression tests across Gmail and Microsoft Graph; parallel objective branches require strict lineage budget accounting so concurrent work cannot outspend owner caps.
- **Invariants Preserved:** All eight Magnus invariants (`inv1_boundary` through `inv8_team`), single-writer checked commits, erasure on `Forget`, and zero developer-prescribed reasoning remain strictly enforced.

## References
- Plan: [`docs/proposals/2026-12-27-10x-autonomy-plan.md`](../docs/proposals/2026-12-27-10x-autonomy-plan.md)
- Prior autonomy foundation: [`decisions/2026-12-26-autonomous-execution-and-recovery.md`](2026-12-26-autonomous-execution-and-recovery.md)
