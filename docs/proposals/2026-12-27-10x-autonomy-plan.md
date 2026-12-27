# Magnus 10x End-to-End Autonomy Plan

**Date:** 2026-12-27  
**Baseline:** `Pyrallonai/Magnus` `main` (`d301576`)  
**Decision Record:** [`decisions/2026-12-27-10x-end-to-end-autonomy-architecture.md`](../../decisions/2026-12-27-10x-end-to-end-autonomy-architecture.md)

---

## 1. Objective and Governing Constraints

Move Magnus from a **verified autonomous-ready kernel** to a **10× end-to-end autonomous digital worker** that discovers relevant work, executes across APIs, browsers, and Office/PDF files, coordinates safely across colleagues, verifies its own deliverables, and finishes multi-day objectives without human babysitting.

Every change in this plan obeys four non-negotiable constraints:
1. **Prime Directive:** Magnus owns judgment. No developer-authored prompt, classifier, rubric, checklist, hidden planner, or synthetic nudge may decide what Magnus considers important, concludes, prioritizes, or tries next.
2. **Kernel Owns Facts & Authority:** Permissions, budgets, spend caps, credentials, event ordering, coverage proofs, idempotency, and erasure are enforced deterministically in Rust and Postgres.
3. **One System:** Evolve the existing kernel, Postgres event log, `open_work`, `attention`, `staging`, `computerd`, and desktop UI in place. No secondary database, separate workflow service, or shadow execution path.
4. **All Eight Invariants Stay Green:** Every phase must preserve `inv1_boundary` through `inv8_team` (132/132 on Strix Beta) plus all CI ratchets (`fmt`, `clippy`, `dead-code`, `size <= 800`, `wiring-check`, `no-scripts`, `retired`, `tokens`).

---

## 2. North-Star Metrics (Measured Continuously on Strix Beta)

Stop measuring autonomy by chat ratings or tool-call counts. Gate every phase on four operational metrics measured against a reproducible multi-day workload suite:

| Metric | Definition | Baseline Target | 10× Target |
| :--- | :--- | :--- | :--- |
| **End-to-End Completion Rate (ECR)** | % of real multi-step jobs producing a verified usable deliverable with **zero** human nudges or manual retries | Measure in Phase 0 | ≥ 85% across standard business workloads |
| **Human Intervention Minutes / Job** | Total human time spent approving, unblocking, taking over, fixing, or re-explaining | Measure in Phase 0 | < 0.5 min / completed job |
| **False-Stop Rate** | % of jobs where Magnus stalls, asks unnecessarily, or abandons work it had authority and capability to finish | Measure in Phase 0 | < 5% |
| **Cost & Latency / Verified Outcome** | Total model tokens + wall time per completed, verified objective | Measure in Phase 0 | 3–5× reduction via delta refs, prefix caching, and local skill reuse |

---

## 3. Phased Implementation Roadmap

### Phase 0 — Autonomy Benchmark Harness & Telemetry Baseline (Weeks 1–2)
**Goal:** Establish objective measurement before changing execution policies so every subsequent phase proves measurable lift.

* **Workloads (`tests/scratch/tests/` + Strix Beta `ci/acceptance.sh`):**
  1. *Multi-day email follow-up & conditional send:* Send initial ask, ingest reply or prove silence past fixed cutoff, execute or cancel cleanly across restart.
  2. *Messy document synthesis:* Ingest 3 attached `.docx`/`.xlsx`/`.pdf` files, reconcile numbers, produce a formula-verified `.xlsx` + `.docx` summary.
  3. *Authenticated web portal extraction:* Log in via vault-filled form, navigate multi-page portal, download CSV, verify parsed output.
  4. *Multi-branch objective with partial block:* One branch awaits an external reply while two independent branches finish research and draft artifacts.
  5. *Cross-person peer handoff:* Person A's Magnus requests bounded status from Person B's Magnus; Person B's private data never leaks; Person A completes deliverable.
* **Runtime Metrics (`crates/magnus/src/usage.rs`, `events.rs`):**
  - Derive per-objective intervention count, wall time, model token count, cache-hit ratio, and verified-output count purely from existing event streams (no extra model calls).
* **Exit Criteria:** Baseline ECR report generated deterministically on Strix Beta; zero impact on `fast.yml` (< 5 min budget).

---

### Phase 1 — Unblock Execution: Certified Delta Sync, Hybrid Browser & Native Artifacts (Weeks 3–6)
**Goal:** Eliminate the top causes of autonomous failure—uncertified mail coverage, brittle browser click loops, and unreadable/unverified files.

#### 1A. Certify Gmail & Microsoft Graph Native Observation (`brokered/google/`, `brokered/microsoft/`, `crates/magnus/src/observation/`, `staging/condition_eval.rs`)
* **Push-first delta sync:** Wire Gmail Watch (`historyId`) and Microsoft Graph change notifications (`deltaLink`) into the existing push-hint intake so eligible changes ingest within seconds instead of waiting on poll intervals.
* **Gap-free coverage certification:** Implement deterministic history-gap detection (`404`/`410` history reset → explicit `UnknownReason::HistoryLost` + bounded resync), provider receipt timestamp precision checks, and pagination completeness proofs.
* **Strict negative proof enablement:** Flip adapter capability certification flags per version for `gmail` and `outlook` only after passing positive, negative, gap, multi-page (65+ pages), duplicate, and concurrent-reply race tests. Unlocks unattended `unless_reply` conditional sends safely.

#### 1B. Hybrid Browser Engine & Durable Authenticated Sessions (`sandbox/`, `browser/`, `crates/computerd/`)
* **Accessibility-tree + visual + network layer:** Expose compact AXTree node refs alongside screenshots, allow read-only network response inspection (JSON/CSV/status capture for authorized origins), and wire direct file downloads/uploads into `/workspace/`.
* **Durable session hygiene:** Persist encrypted per-person browser profiles across VM sleep/wake; support vault-backed username/password/TOTP/passkey auto-fill strictly inside the boundary (never exposing secret values to the model).
* **10-second takeover resume:** When an unavoidable human gate (hardware key, biometric, bank SMS, CAPTCHA) triggers, attach a structured `takeover_request` bound to the exact `open_work` operation so completing the 10-second takeover resumes the in-flight run seamlessly without losing state.

#### 1C. Lossless Native Document Tooling & Deterministic Artifact Verification (`crates/magnus/src/evidence/`, `sandbox/`)
* **First-class Office & PDF stack:** Pair the existing pure-Rust DOCX extractor and `ironcalc` spreadsheet engine with deterministic `.docx`/`.pptx`/`.pdf` read/edit/render checks in the sandbox so attached documents are always immediately inspectable without copy-paste.
* **Runtime verification facts:** Automatically attach verifiable check facts to produced artifacts (`formula_errors: 0`, `page_render_ok: true`, `provider_readback_id`, `tests_passed: true`) recorded in the event log—giving Magnus factual proof of output quality without any LLM judge.

#### 1D. Agent-Authored Reusable Local Skills (`sandbox/`, `crates/magnus/src/computer/`)
* Let Magnus create, unit-test, version, and invoke small executable scripts in a dedicated `/workspace/skills/` area on its own computer for recurring workflows.
* Strictly owner-scoped and inspectable/deletable by the person; never shipped as developer-prescribed universal scripts.

* **Exit Criteria:** Gmail & Outlook pass full coverage-proof certification; browser workload turns drop ≥ 5×; 100% of attached `.docx`/`.xlsx`/`.pdf` fixtures open and verify without manual user re-upload.

---

### Phase 2 — Remove the Approval Tax: Earned Authority & Delayed Undo (Weeks 7–10)
**Goal:** Cut human intervention minutes by 10× while keeping blast radius strictly bounded by cryptographic and policy guarantees.

#### 2A. Blast-Radius-Tiered Standing Mandates (`crates/magnus/src/policy/`, `connectors/standing.rs`)
* Extend Cedar policy templates and standing grants to represent three crisp risk tiers:
  - **Tier 1 (Autonomous / Reversible):** Reads, private drafts, internal notes, sandbox computation, artifact creation. Always runs unattended within budget.
  - **Tier 2 (Bounded External / Grace-Windowed):** Replies to known counterparties/threads, calendar updates for internal attendees, issue/PR comments, bounded financial actions below an owner-configured cap. Enforced via Cedar + exact destination allowlists + spend ledger.
  - **Tier 3 (Irreversible / High-Impact):** New external recipients outside mandate, above-cap spend, account/permission mutations, destructive deletes. Always requires explicit owner approval.

#### 2B. Delayed Dispatch with One-Click Undo (`crates/magnus/src/staging/`, `boundary.rs`)
* Add an optional `grace_window_secs` on Tier-2 standing mandates.
* Execution flow:
  1. Kernel validates standing mandate, Cedar policy, spend cap, and destination digest, then commits a fenced `EffectReservation` with `dispatch_at = now + grace_window_secs`.
  2. Person receives a quiet, non-blocking notification showing exact destination, payload summary, and **Cancel** / **Edit** / **Send now** controls.
  3. At `dispatch_at`, the existing checked `DispatchAttempted` fence re-verifies no cancellation, edit, revocation, or incoming reply arrived, and dispatches atomically.
* **Invariant preserved:** Zero duplicate sends; cancelling before `dispatch_at` leaves no reusable approval.

#### 2C. Evidence-Backed Trust Promotion (`crates/magnus/src/staging/`, `desktop/ui/`)
* Compute deterministic approval-streak facts from the event log (e.g., *N consecutive approvals for `(app, action, destination_scope)` with zero edits or rejections*).
* Surface a single, optional upgrade prompt in the UI (*“Approve as a Tier-2 standing mandate with a 10-minute undo window?”*). Only an authenticated owner click creates the grant—never inferred or auto-enabled by Magnus or code.

* **Exit Criteria:** Human intervention time drops ≥ 70% on repeat business workflows; `inv1_boundary`, `inv4_taint`, `inv6_policy`, and `payments` stay 100% green with new grace-window race and revocation tests.

---

### Phase 3 — Multi-Branch Objectives & Autonomous Peer Network (Weeks 11–14)
**Goal:** Turn Magnus into a concurrent, multi-day digital worker that collaborates across colleagues without breaking compartment privacy.

#### 3A. Concurrent Branching Under One Durable Objective (`crates/magnus/src/open_work/`, `run/`)
* Extend `open_work` branch tracking so an objective can spawn parallel, isolated `AutonomousTask` child runs (e.g., Branch A waits on vendor email, Branch B pulls ERP report in browser, Branch C drafts deck).
* Each child inherits the parent's unattended classification, lineage spend cap, audience, and notification limits (already modeled in Change 1), checkpoints its own artifacts, and notifies the parent via durable events on completion or blocker.
* A blocked or failed branch never stalls sibling branches.

#### 3B. Policy-Governed Peer-to-Peer Magnus Handoffs (`crates/magnus/src/shared/`, `boundary/`)
* Generalize `peer_ask` into structured, auditable **agent-to-agent requests** within shared projects:
  1. Alice's Magnus emits a typed `PeerRequest` (question/artifact need, disclosure scope, deadline) addressed to Bob's Magnus inside a shared project both belong to.
  2. Policy check on Bob's side determines whether Bob's standing peer mandate permits unattended answering or queues a 1-tap `peer_ask` card for Bob.
  3. Bob's Magnus runs strictly inside Bob's compartment with only Bob's credentials/apps, passes the existing outbound safety screening (`inv4_compartments`, `inv8_team`), and posts only the verified, safe answer back to Alice's objective.
* **Strict privacy invariant:** Zero credential delegation, zero raw private file leakage, full audit trail in both people's event logs.

#### 3C. Push-First Cross-Channel Continuity (`crates/magnus/src/channels/`)
* Bind email forwarding, Slack threads, and Telegram messages to durable `open_work` IDs so a job started anywhere continues seamlessly and delivers verified results back to the originating channel—or completes silently when configured.

* **Exit Criteria:** Multi-branch objective test finishes 2 independent branches while 1 branch is held; autonomous peer handoff completes in < 60s with `inv4_compartments` and `inv8_team` proving zero cross-compartment leakage.

---

### Phase 4 — Outcome-First Surface & 5-Second Unblock Loop (Weeks 15–18)
**Goal:** Shift user behavior from "prompting a chatbot" to "directing an autonomous worker."

#### 4A. Three-View Autonomous Cockpit (`desktop/ui/`)
Keep instant, lightweight chat at the center for direct questions, while elevating three calm operational views:
1. **Done for you:** Chronological ledger of verified deliverables, completed external actions, and active grace-window undo buttons.
2. **In flight:** Active multi-day objectives with live branch status, attached evidence, and next scheduled wake/dependency.
3. **Needs 1 decision:** Consolidated, high-signal queue for Tier-3 approvals, ambiguous choices, and 10-second browser takeovers.

#### 4B. 5-Second Unblock Cards Everywhere (`crates/magnus/src/channels/`, `desktop/ui/`)
* Render compact, cryptographically bound decision cards (Approve / Edit / Cancel / Decline) in Slack, Telegram, email reply links, and desktop/mobile notifications using the exact `command_id` + `expected_revision` idempotency protocol.
* Eliminates multi-hour stalls caused by waiting for the user to reopen the desktop app.

#### 4C. First Autonomous Win in 5 Minutes (`desktop/ui/`, `crates/magnus/src/onboarding/`)
* Immediately after connecting mail/calendar/files, trigger a single authorized discovery run that surfaces 2–3 concrete, ready-to-use private drafts (e.g., meeting briefing, unanswered commitment draft) with zero notifications until ready—demonstrating real autonomy on Day 1 without requiring the user to engineer a prompt.

* **Exit Criteria:** `desktop_screens` Playwright suite extended to cover the outcome views and grace-window cancel flow; Day-1 onboarding produces a verified private deliverable within 5 minutes of connector sign-in.

---

### Phase 5 — Compounding Efficiency & Enterprise Scale (Weeks 19–22)
**Goal:** Make 24/7 autonomy economically predictable and effortless to roll out across 20–500 person organizations.

* **Pointer-based working memory & stable prefix caching:** Keep model request prefixes deterministic across turns and wakes; pass immutable evidence handles (`evidence_locate`/`evidence_read`) and changed-ref deltas rather than replaying history—targeting 3–5× lower token spend per objective.
* **Adaptive model tiering by step complexity:** Keep ingestion/sync at zero LLM cost (pure Rust); honor provider-native adaptive reasoning (`run/auto_reasoning.rs`) with explicit owner budget visibility.
* **Zero-friction org rollout:** Single-pass SSO + M365/Google Workspace + baseline Cedar policy templates + org spend caps + instant global kill switch in Admin.

---

## 4. Verification & Risk Register

| Risk | Mitigation Built Into Architecture |
| :--- | :--- |
| **Unintended external action under standing mandate** | Cedar policy + destination/payload digest binding + spend caps + grace-window undo + instant kill switch |
| **Provider delta sync gaps causing false "no reply" sends** | Per-adapter certification gate; any gap/truncation/reset returns `Unknown` and holds safely |
| **Parallel branches exceeding user spend budget** | Shared lineage spend accounting enforced in the checked writer before every run/call |
| **Regression back into scripted cognition** | `ci/no-scripts.sh`, `tests/invariants/tests/inv5_model_decides.rs`, and adversarial spec-completion audits |
| **Silent breakage in live VM/browser flows** | Strix Beta `acceptance.yml` running full KVM invariants + ECR benchmark suite before releases |
