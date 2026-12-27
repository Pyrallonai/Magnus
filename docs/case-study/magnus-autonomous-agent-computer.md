# Designing Magnus: An Autonomous Agent Computer Built Like a Distributed Systems Kernel

*A technical case study on why real AI autonomy is a systems-engineering problem—not a prompting problem—and how we built a 193,000-line Rust kernel, per-person KVM sandboxes, cryptographic credential isolation, and 132 live invariant tests to prove it.*

---

## 1. The Thesis: Why Most AI Agents Stall, Hedge, or Leak

Watch an autonomous AI agent try to complete a real, multi-day business job—chasing an overdue vendor invoice, reconciling three attached Word and Excel files against a web portal, coordinating a colleague's input, and sending a conditional follow-up if no reply arrives by Thursday at 9:00 AM.

Almost every production agent fails in one of two ways:

1. **Fragile autonomy (it stalls or hallucinates):** It loses state across restarts, drops concurrent replies, burns 40 turns clicking a web UI, forgets what a tool returned two turns ago, or hedges and asks the user to paste the file back into chat.
2. **Unsafe autonomy (it leaks or double-fires):** It puts OAuth tokens and passwords into model-reachable environments, blindly executes external writes after reading untrusted web/email text (prompt injection), or retries a network timeout and sends the same payment or email twice.

Most agent frameworks respond to these failures by adding *more prompts*: planner prompts, reviewer personas, semantic pre-filters, self-critique loops, retry nudges, and tone instructions.

**Building Magnus taught us the exact opposite lesson:**

> **Magnus owns judgment. The kernel owns facts, authority, evidence, resources, and survival.**

Developer-authored reasoning scripts, hidden classifiers, and corrective nudges do not create reliable autonomy—they *destroy* it. When code decides ahead of time what email matters, forces a fixed tool sequence, or rewrites a model's response into a canned apology, the agent loses the ability to think and recover. Conversely, when you put **security, persistence, crash recovery, idempotency, credential isolation, and evidence integrity into a deterministic Rust kernel**, you can strip away scripted prompts and let the model actually own the outcome.

---

## 2. What Magnus Is

Magnus is a self-hosted **autonomous digital worker** built as a server kernel paired with a cross-platform desktop app (Tauri + zero-build vanilla JavaScript).

* **One personal Magnus per person:** Every user gets their own agent, their own isolated Linux microVM computer (`crates/computerd` over KVM), their own encrypted credential vault, their own connected apps (18+ catalog integrations across Google, Microsoft 365, Slack, GitHub, Linear, Stripe, QuickBooks, Xero, Shopify, Notion, and more), their own schedules, and their own memory.
* **Privacy-preserving shared projects:** A shared project is not a shared super-agent with unioned credentials. It is a shared conversation with shared files and shared knowledge where **whoever asks gets an answer from their own Magnus**, executing strictly under only their own permissions, with outbound screening before anyone else sees the reply.
* **Real scale, single-binary discipline:**
  - **193,053 lines of Rust** across 832 source files and 9 workspace crates (`magnus`, `computerd`, `local`, `adapter-anthropic`, `adapter-openai`, `adapter-gemini`, and protocol crates).
  - **27,649 lines of zero-build JavaScript** (typed with JSDoc) and **4,884 lines of CSS** powering the Tauri desktop app and web interface.
  - **805+ Architecture Decision Records** in `decisions/` documenting every major product and engineering choice with its rationale.
  - **132 live invariant and evidence tests** executing against real Postgres, real KVM microVMs, real brokered MCP servers, and real headless Chromium on dedicated hardware (Strix Beta).

---

## 3. System Architecture

```mermaid
flowchart TD
    U["User (Desktop / Web / Slack / Telegram)"] --> API["Axum HTTP & WebSocket API"]
    C["Connectors & Webhooks (Gmail, M365, Slack, MCP)"] --> OBS["Observation & Delta Sync"]
    T["Due Timers & Schedules"] --> ATT["Durable Attention & Delivery Index"]

    API --> CW["Checked Batch Writer (Single-Writer Postgres Event Log)"]
    OBS --> CW
    ATT --> CW

    CW --> PROJ["In-Memory & Durable Projections\n(open_work, staging, attention, memory)"]
    PROJ --> LOOP["Neutral Agent Loop (Multi-Provider Adapters:\nAnthropic, OpenAI, Gemini)"]

    LOOP --> BOUND["Execution Boundary\n(Cedar Policy + Rule-of-Two + Spend Caps + Dispatch Fence)"]
    BOUND --> VAULT["ChaCha20-Poly1305 Vault\n(Credentials Never Enter Model Context)"]
    BOUND --> VM["Per-Person KVM Computer (computerd)\n(Desktop, Files, Browser, Native Docs)"]
    BOUND --> EXT["Brokered Connectors & External Side Effects"]
    VAULT --> EXT
    VAULT --> VM

    VM --> CW
    EXT --> CW
```

### Core Architectural Pillars

#### A. Append-Only Postgres Event Log + Checked Batch Writes
Every state transition—observations, wait registrations, delivery leases, settlements, approvals, conditional reservations, dispatch attempts, tool receipts, and erasures—flows through a single serialized checked writer (`commit::Writer::try_write`).
* A write closure evaluates current projection state, compares expected cursors, revisions, and generations, and appends an entire consistent batch atomically—or returns a typed conflict or prior idempotent receipt.
* **No network, model, or vault I/O ever executes under the write lock.**
* Historical event kinds are never edited or deleted; retired kinds keep a read-only decoder so full log replay and encrypted backups remain valid forever.
* User-identifiable data and secrets live in owner-scoped erasable storage so `Forget` erasure removes personal data without corrupting audit log integrity.

#### B. Cryptographic Credential Isolation & Per-Person KVM Sandboxes
* **The model never sees secrets.** Credentials live in a streaming `ChaCha20-Poly1305` vault keyed with Argon2. When Magnus calls an external connector or signs into a web form, the execution boundary injects credentials inside the runtime or browser control plane—never into model context or tool outputs.
* **Real hardware isolation (`crates/computerd`):** Each person's agent computer runs in its own KVM microVM with signed guest images (`minisign-verify`), copy-on-write overlays, egress filtering, and sub-2-second cold boot (~340 ms VM launch, ~1.6 s to ready agent + screen stream).
* **Live screen takeover and handback:** When a site demands human authentication (2FA, biometric, CAPTCHA), the person takes live mouse/keyboard control of the VM screen in the desktop app, pauses Magnus automatically, finishes sign-in, and hands control back—all logged in the activity timeline.

#### C. Deterministic Policy & Rule-of-Two Execution Boundary
Every side-effecting call passes through `crates/magnus/src/boundary/`:
* **Cedar policy engine (`cedar-policy` 4):** Organization rules and person-level standing grants are evaluated deterministically against typed principals, actions, resources, and risk classes (`read`, `reversible_write`, `external_send`, `financial`, `sandbox`).
* **Rule-of-Two defense against prompt injection:** Once a run ingests untrusted outside content, any transmitting action—external connector writes, payments (`Risk::Financial`), or local commands with network capability—is automatically elevated to explicit review with cryptographic `shown_hash` and destination binding.
* **Per-operation fencing & idempotency:** Conditional and staged external writes use a closed `DispatchBinding { reservation_id, operation_id, generation }`. In the final transaction before network I/O, the kernel atomically checks revision, approval, destination digest, incoming replies, and attempt generation before committing `DispatchAttempted`. Unfinished or uncertain provider calls reconcile via read-back or idempotency keys—never blind write retries.

#### D. Neutral Runtime & Single Disposition (Upholding the Prime Directive)
Early versions of Magnus accumulated "helpful" developer scaffolding: ten persona markdown files, keyword urgency filters, an LLM pre-triage gate that hid "uninteresting" emails, corrective prose nudging the model when it replied with text on a task, and a context-cutting panic handler (`when_lost`).

We systematically audited and deleted all of it:
* **Zero semantic pre-triage:** Every authorized observation creates a durable, independently trackable delivery record. Batching saves compute without hiding inputs.
* **Single attempt disposition (`run/disposition.rs`):** Every exit—chat reply, explicit `task_complete`, `task_fail`, truncated stream, refusal, review yield, or scheduled occurrence—passes through one typed reducer with normalized provider `StopReason`s across Anthropic, OpenAI, and Gemini.
* **Per-operation resource bounds instead of scripted recovery:** Identical reads cache their results; repeated identical failures back off per operation and return factual structured receipts while leaving unrelated work runnable.
* **Pointer-based evidence handles:** Attached documents (including pure-Rust bounded DOCX extraction via `flate2`/`crc32fast` and live formula evaluation via `ironcalc`) are addressable by immutable evidence ID and byte/line range rather than lossy chat summaries.

---

## 4. Hard Engineering War Stories (Real Bugs Caught & Proved)

Real systems engineering lives in edge cases. Four concrete failures we hit—and the invariants we built to make them impossible to regress:

### 1. The "Failed Poll Satisfies Silence" Trap
* **Bug:** A conditional send (*"follow up if no reply by 09:00"*) checked whether a poll had been *attempted* after 09:00. When both poll attempts failed with network errors and 20 seconds elapsed, the freshness check mistakenly treated the failed attempt as proof of no reply—and risked firing an email when the reply was sitting unread on the server.
* **Fix:** Separated scheduling clocks from verified source coverage (`CoverageProofV1`), bound conditions to immutable provider account IDs + connection generations, and required explicit `Replied | Satisfied(proof) | Unknown(reason, retry_at)` evaluation. Any failed read, truncated page, wrong account, or history gap returns `Unknown` and holds safely—never silently converting into an unconditional send.

### 2. The Quietly Dropped Boundary Check
* **Bug:** While refactoring connector transmission detection, built-in `"local"` commands with network access and `"payments"` actions were omitted from `action_transmits`, weakening Rule-of-Two gating on two high-risk sinks.
* **Fix:** Live Strix Beta invariant suites (`payments.rs` and `inv8_layers.rs`) caught the regression immediately before release. We restored explicit coverage in `boundary/dispatch.rs::action_transmits` and added unit regression tests alongside the live KVM invariants.

### 3. When Developer Helpfulness Chokes Agent Agency
* **Bug:** Users reported that Magnus repeatedly hedged, apologized, and claimed it couldn't read attached Word documents—even when it had tools to inspect them. Investigation revealed layered developer scripts: a hidden pre-triage filter, flattened transcript summaries that erased tool outputs from prior turns, a retired `task_contract` instruction contradicting the live tool registry, and corrective text nudges fighting the model.
* **Fix:** Deleted all 10 persona files, semantic triage, `work_status`, `task_contract`, and transcript flattening; added `ci/no-scripts.sh` to CI; and wired real `evidence_locate`/`evidence_read` handles with pure-Rust DOCX extraction so the model inspects exact source bytes directly.

### 4. Substring Selector Collision in Live Browser Takeover Tests
* **Bug:** In the live Chromium + KVM screen-takeover test (`desktop/tests/screens.mjs`), clicking *"I'm done"* to hand control back immediately failed with `the screen was not handed back ('alice' !== null)`.
* **Root Cause:** Playwright's `getByRole("button", { name: "Take control" })` performs a case-insensitive substring match. While the user held takeover, Nova's avatar button set its accessible label to `"letting you take control"`—so `waitFor()` resolved instantaneously against the avatar button *before* `POST /v1/computers/{id}/handback` even left the browser!
* **Fix:** Targeted the control strip's exact button (`button[data-take]`), updated stale pre-unification project selectors, and verified all 13 live browser + KVM steps passing in 55 seconds.

---

## 5. Keeping a 193,000-Line Codebase Honest: Ratchets & Live Invariants

Documentation and code reviews alone rot at scale. Magnus enforces architectural rules mechanically in CI:

* **Eight executable security & correctness invariants (`tests/invariants/`):**
  1. `inv1_boundary` (18 tests) — No side effect bypasses the boundary.
  2. `inv2_credentials` (16 tests) — No secret ever reaches model context, logs, or unauthorized hosts.
  3. `inv3_event_log` & `inv3_coedit` (15 tests) — Crash recovery, canonical replay, erasure, and co-edit integrity.
  4. `inv4_compartments` & `inv4_taint` (28 tests) — Strict per-person isolation and Rule-of-Two taint enforcement.
  5. `inv5_model_decides` (6 tests) — All app calls trace to model decisions; budgets and outages hold cleanly.
  6. `inv6_policy` (17 tests) — Cedar org/personal policy enforcement across every entry point.
  7. `inv7_verify` (4 tests) — Deliverable verification and read-back evidence.
  8. `inv8_layers` & `inv8_team` (20 tests) — Defense-in-depth layering and shared-project outbound screening.
  * Plus `payments` (3), `outside_agents` (5), `generated_connector` (1), and `desktop_screens` (1) = **132/132 passing** on real KVM hardware.
* **Monotonic CI ratchets (`ci/ratchet.sh`, `ci/fast.sh`):**
  - `size`: Every non-test `.rs` file stays under 800 lines; legacy oversize files may only shrink.
  - `clippy` & `dead-code`: Zero `unwrap()`/`expect()` outside tests; warning counts may only fall (`dead-code = 0`, `clippy <= 2`).
  - `wiring-check`: Verifies every declared event kind, route, and tool is wired end-to-end—preventing "implemented in types, never called in production" gaps.
  - `retired`: Enforces *replaced means removed*—retired concepts cannot reappear in code or docs.
  - `no-scripts` & `tokens`: Prevents scripted wording and measures serialized model-input budgets.

---

## 6. What Comes Next: 10x End-to-End Autonomy

With the kernel, sandboxing, event log, and 132 invariants verified green, the next architectural step ([ADR `2026-12-27-10x-end-to-end-autonomy-architecture.md`](../../decisions/2026-12-27-10x-end-to-end-autonomy-architecture.md) and [Plan `2026-12-27-10x-autonomy-plan.md`](../proposals/2026-12-27-10x-autonomy-plan.md)) focuses on removing the remaining friction between capability and zero-babysitting completion:
1. **Earned, blast-radius-tiered standing mandates + delayed undo dispatch** (replacing synchronous approval stalls with cryptographically bounded grace windows).
2. **Certified Gmail/Graph push delta sync** unlocking strict negative coverage proofs (`unless_reply`) and sub-second wakes.
3. **Hybrid AXTree + visual + network browser control** with durable authenticated sessions and agent-authored local skills.
4. **Concurrent multi-branch objectives and policy-governed peer-to-peer Magnus handoffs** across colleagues.
5. **Outcome-first UI + 5-second cross-channel unblock cards**, gated continuously on **End-to-End Autonomous Completion Rate (ECR)**.
