# 2026-12-24 — Connection generations and native mail observation (Order 0b)

## Decision
Implement Order 0b of the Autonomous Agency Revision 2 specification:

1. **Monotonic connection generations (`ConnectionChangedV1`):**
   - Project `Ev::ConnectionChanged(ConnectionChangedPayload)` in `State::connections` keyed by `(owner, connector, slot)`, tracking monotonic `generation`, `lifecycle` (`pending`, `active`, `disconnected`), opaque `subject_ref`, nonsecret `credential_version`, `grant_revision`, `selector_revision`, and `subject_inherited_ok`.
   - Keep raw provider identifiers (`provider_subject`, `account_label`) in owner-scoped erasable `public.content` with `#[serde(default)]` for clean replay after person erasure.
   - Sign-in and replacement use a two-phase checked write: allocate a `pending` generation under `try_emit_all` (immediately invalidating prior generations and stopping the old microVM), write versioned vault tokens outside the writer lock, then compare-and-activate the exact pending generation so obsolete callbacks cannot reactivate older generations.
   - Verified token refresh for the same principal, slot and scope rotates `credential_version` without resetting `generation`, while rejecting a changed provider subject.
   - Disconnection commits a `disconnected` tombstone before credential cleanup or provider revocation.
   - Switching the default account bumps `selector_revision` for `(owner, connector)` while keeping explicit unrelated slots independent.
   - Crash reconciliation inspects unfinished `pending` entries against the vault outside the writer lock and holds verification whenever identity or generation is uncertain.

2. **Internal observation contract (`io.magnus/observe`, `FeedAdvancedV1`):**
   - Define the wire contract (`ObserveV1`, `ObservationPageV1`, `ChangeV1`, `CoverageGap`) once in `magnus-brokered-kit::observe` and serve it via internal JSON-RPC method `io.magnus/observe`, strictly excluded from MCP `tools/list` and `tools/call`.
   - Extend `config::Watch` with an optional typed `ObservationDescriptor` validated in `watch_reads::fault` (rejecting duplicate `source_id`, unknown `protocol_version`, and unknown `adapter_kind`), while keeping legacy `[[watch]]` definitions as bounded discovery feeds with no negative proof.
   - Bind `FeedKey` to `(owner, connector, slot, connection_generation, subject_ref, source_id, canonical_scope_digest, definition_revision)` excluding pagination tokens; commit `Ev::FeedAdvanced` via `try_emit_all` enforcing active generation, optimistic cursor match, `(object_id, revision)` deduplication, and gap preservation across resets.
   - Intersect advertised predicates against the kernel capability matrix (`observation::coverage`), starting with neither mail adapter certified for strict negative absence proofs.
   - Route native brokered watches through `Kernel::poll_native_watch` so a native binding owns synchronization and never dispatches a second legacy poll.

3. **Native mail observation adapters (`gmail_history_v1`, `graph_messages_delta_v1`):**
   - **Gmail (`brokered/google-workspace/src/gmail_observe.rs`):** Captures mailbox `historyId` anchor via `/profile` before full `messages.list` pagination, replays `history.list` from anchor through terminal page before publishing cursor, hydrates affected messages with thread/reply headers and `internalDate`, resolves self send-as aliases, flags imported timing skew (`ambiguous_import`), handles expired `startHistoryId` (HTTP 404) with full resync + `history_lost` gap, and records `deletion_gap` for deleted/vanished messages.
   - **Microsoft 365 (`brokered/microsoft-365/src/outlook_observe.rs`):** Uses per-folder message delta with `Prefer: IdType="ImmutableId"` on every call, follows opaque `@odata.nextLink` across empty pages to `@odata.deltaLink`, strictly validates approved `https://graph.microsoft.com/v1.0/me/mailFolders/` links before any request (zero wrong-origin requests; rejects foreign links with `foreign_link` gap), handles folder moves, repeated updates, HTTP 410 token resets (`history_lost`), and throttling (`provider_lag`), and always reports `completeness_basis = "eventual_delta"` (or `"incomplete"`).

## Reason
Display labels and timestamps cannot safely identify an OAuth principal across replacements, refreshes, revocations, or crashes; and legacy top-N search polls drop replies beyond page size 25/50, cannot distinguish same-snippet replies or self aliases, and mix observation with agent tools. Moving observation to an internal kernel-owned protocol over versioned connection generations gives durable, gap-aware evidence without any model call, keyword filter, or prescribed reasoning.
