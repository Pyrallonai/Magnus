# Checked writes, isolated interactive reads, and guarded plan approvals (Order 0a)

## Choice
1. Added `commit::Writer::try_write` (`WritePlan::{Append, Replay, Conflict}`, `WriteOutcome::{Committed, Replayed, Conflict}`) and `Kernel::try_emit_all` (`CheckedPlan`) on the existing single-writer lock. Failed Postgres appends project nothing into `State` and leave `last_seq` unchanged; replayed and conflicting commands return without touching Postgres or running post-commit hooks.
2. Removed the `note_watched` callback from `boundary/call.rs`. Interactive and model tool reads return only their scoped receipt and evidence and never mutate watch baselines, poll clocks, or conditional plan state.
3. Guarded the planned-send branch in `staging/routes.rs` before any edit, native draft update, or immediate-send fallback:
   - Initial unedited approval commits once via `approve_plan_checked`.
   - Repeated identical approvals before due time replay the original approval receipt with zero additional events, draft edits, or sends.
   - Conflicting or ambiguous resubmissions (including edits against an already-approved plan or replayed edits against an invalidated revision) return `409 Conflict` before any `update_draft` or `send_staged` call.
   - A genuine edit on an unapproved plan atomically invalidates the old revision (`Resolution::Edited`) and restages a fresh unapproved planned item (`approved_by: None`).
4. Held unsupported conditional (`unless_reply`) sends during migration: removed tool-prefix / timestamp-only release (`reply_reads` / `replies_read`), persisted a visible `staging::Change::Held` with the original `plan.at + 60m` deadline (or immediately when no eligible source exists), and stopped downgrading conditional sends into plain unconditional sends via `Change::Unplanned` (kept for historical replay and unconditional plans).

## Reason
Closes the duplicate-approval immediate-send fallthrough, stops interactive/filtered reads from corrupting watch windows or postponing polls, prevents failed transactions from projecting permissions, and blocks uncertified automatic conditional release while native observation feeds and coverage proofs land in Orders 0b–0c.
