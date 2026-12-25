# Complete end-to-end wiring for autonomous agency Revision 2

Date: 2026-12-25

## Decision
Wire every previously scaffolded Revision 2 subsystem end-to-end into the live kernel loops and close all remaining runtime, efficiency, prompt-hygiene, and acceptance gaps:

1. **Conditional send evaluation, source binding, and boundary fencing (`staging/condition_eval.rs`, `staging/plan.rs`, `staging/condition_routes.rs`, `boundary.rs`):**
   - Bind concrete `BoundSource` entries (active `ConnectionChanged` generations, `subject_ref`, `FeedKey` binding IDs, and linked wait generations) at staging time (`plan_send_tool`), legacy approval (`approve_plan_checked`), and `POST /v1/staged/{id}/condition` (`Approve` / `RenewVerification`), persisting `condition_deadline` across renewals.
   - Route due conditional sends in `send_planned` through `staging::condition::evaluate()` instead of hardcoded stubs, executing `Satisfied` proofs via checked `EffectReservation` + `send_staged_with_binding`, resolving `Replied` atomically, and holding `Unknown` visibly without converting conditions into unconditional send authority.
   - Enforce `verify_dispatch_fence` atomically inside `boundary.rs` before `Ev::Intent` + `Change::DispatchAttempted` commit, verifying active reservation, active connection generations, zero newly recorded feed gaps, and no conflicting unresolved attempt.
2. **Incomplete observation page positive matching (`observation/sync.rs`):**
   - Apply positive reply matches and conditional-plan cancellations immediately even when `saw_complete == false`, while withholding `answered_polls` and `WatchedSeen` advances until a complete round commits.
   - Project `last_read_start`, `last_read_finish`, `latest_page_strict_ok`, and `matching_high_water_seq` onto `FeedState` from committed `FeedAdvanced` events.
3. **Durable delivery lifecycle, ordered `DueIndex`, and `InitiativeState` backoff (`attention/runtime.rs`, `kernel.rs`, `proactive.rs`, `open_work/turn.rs`, `run/memory.rs`):**
   - Claim pending links atomically with `DeliveryLease` on wake/turn start, settle covered links (`Responded` + `DeliverySettled`) on completed responses, abandon links back to `Pending` when a run ends without response, and reclaim expired leases safely in `Kernel::sweep`.
   - Drain pending links in deterministic `DueIndex` order (`RegisteredReply` before `AmbientBatch`), passing actual persisted source IDs, revisions, and binding IDs (`format_delivery_refs`) instead of bare item counts.
   - Wake `Kernel::sweep` via `due_notify` and `next_sweep_wait` bounded by `MAX_SWEEP_RECOVERY_MS`, and enforce `InitiativeState` empty-window backoff on cadence runs with automatic reset on new active connections or delivery batches.
4. **Capacity enforcement and off-path tool catalog refresh (`wake_budget.rs`, `run/tool_refresh.rs`, `run/mod.rs`):**
   - Enforce all 10 optional daily per-class and aggregate token/USD caps on `ProactiveCapacity` using provider-reported run usage, and defer non-owed (`Ambient` / `Initiative`) background starts when foreground interactive work is running or owed deliveries are waiting.
   - Serve fresh, cached, or versioned pinned connector catalogs immediately on interactive turns while refreshing and screening stale `tools/list` entries off-path in deduplicated background tasks driven by `Kernel::sweep`.
5. **Continuity, static system prefix, memory watermarking, and acceptance (`evidence.rs`, `chat_thread/entry.rs`, `run/mod.rs`, `proactive.rs`, `run/memory.rs`, `run/lost.rs`, `instructions/tools.json`, `ci/acceptance.sh`):**
   - Record `tool`, `call_id`, and `seq` in `evidence::recent_steps`, prefer recorded tool names in `steps_line`, and preserve non-empty/non-running `Body::Turn` entries in `transcript_line`.
   - Keep the system prompt server-static (`harness_static_text`) and move mutable per-person watched apps and scheduling state into a typed `harness_state` data block inside messages; remove automatic `Open disagreements` and `Already told them` replay from `review_context`.
   - Enforce a per-person scoped `last_seq` watermark and inline fact cap in `memory_pass`, remove the obsolete `monologue` branch in `run/lost.rs`, clean retired terminology in `tools.json` + `tool_specs.snapshot.json`, and add `brokered_watch` to default `ci/acceptance.sh` plus extended §1.1 regressions in `approved_plans.rs`.

## Reason
Leaving core Revision 2 modules scaffolded without live callers meant conditional evaluation, durable delivery leases, ordered due scheduling, token/USD capacity limits, and off-path tool refresh were not protecting production runs. Wiring every subsystem end-to-end with targeted regression tests closes all audited gaps under one unified architecture.
