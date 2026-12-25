# Order 3: Minimal developer-authored identity, immutable authority boundary, authorship-preserving context, and removal of prescribed scripts

## Decision
Implement Revision 2 §1, §2, §5, §6, and §7 across `instructions/identity.md`, `context/{mod,source,render,tests}.rs`, `run/{mod,transcript,agent_loop,records,lost,finding,memory}.rs`, `relationship.rs`, `task_goal.rs`, `onboarding/edits_teach.rs`, `open_work/tool.rs`, `ci/ratchet.sh`, and `ci/token-budget-baseline`:

1. **Minimal verbatim identity & single immutable authority declaration**: create `crates/magnus/instructions/identity.md` (268 bytes) paired with `context::render::AUTHORITY_DECLARATION`, shared across every run origin (chat, task, schedule, observation, initiative, subagent). Delete all 10 superseded persona/script instruction files (`agent.md`, `character.md`, `chat.md`, `review.md`, `discovery.md`, `discovery-company.md`, `discovery-app.md`, `opener.md`, `opener-app.md`, `welcome.md`), and lower `ci/token-budget-baseline` to 268 bytes.
2. **Preserve authorship & static prompt prefix**: emit prior chat turns as alternating `Role::User` / `Role::Assistant` messages via `run::transcript::messages` instead of flattening them into the first user message; move mutable company and personal context out of the static system prompt string into typed scoped data blocks (`context::render::render_data_block`) so provider prompt caches stay warm across turns.
3. **End automatic replay of unrelated history**: stop automatically replaying unrelated assistant answers (`recent_to`), reactions, disagreements, and suggestion ledgers into every run in `relationship::person_context`; keep explicit user-controlled notes, memory, grants, commitments, open work, and deletion records.
4. **Remove remaining prescribed scripts & redundant work**:
   - Delete `"Write the task's contract from what the person said there"` from `task_goal::from_chat`.
   - Remove `open_work_nudge` clerical rejections and the `"Your reply called no tool, so nothing happened..."` nagging notice in `run/agent_loop.rs` and `run/records.rs`.
   - Replace silent context-cutting, model-swapping, and `"and has nothing left to try"` messaging in `run/lost.rs` with a neutral repetition-bound pause preserving prior attempts.
   - Delete coded preference-inference heuristics (`detect_patterns`) from `onboarding/edits_teach.rs` while keeping raw edit handle tracking and erasure.
   - Filter authorized tools (`self.admitted`) before truncating keyword hits in `run/finding.rs`, and remove the compaction exemption on old `find_tools` schema dumps in `run/mod.rs`.
   - Extract only the current private exchange in `run/memory.rs::exchange` instead of re-sending the entire earlier conversation transcript on every turn.

## Reason
Enforce the prime directive that Magnus owns judgment while the runtime owns facts, authority boundaries, evidence preservation, and resource limits—simultaneously eliminating prompt bloat, cache churn, clerical nagging, and redundant full-history reprocessing.
