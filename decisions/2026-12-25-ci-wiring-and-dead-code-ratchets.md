# CI production-wiring and non-test dead-code ratchets (2026-12-25)

## Choice
Add two mechanical fast-tier checks to `ci/fast.sh` and record the completion gate rule in `AGENTS.md`:

1. **`ci/wiring-check.sh` + `ci/wiring-allowlist.txt` (tested by `ci/wiring-check-test.sh`)**:
   - Fails fast CI if any variant of `Ev` (`crates/magnus/src/events.rs`) or any `crate::<mod>::Change` sub-enum wrapped by `Ev` has zero non-test production construction sites unless explicitly allowlisted (retired replay kinds or tracked gaps).
   - Fails fast CI if any `pub fn` / `pub async fn` on `impl Kernel` has zero non-test production call sites unless explicitly allowlisted.
   - Strict one-way ratchet: once a listed symbol gains a production caller/emitter, CI fails until its allowlist entry is removed.
2. **`ci/ratchet.sh dead-code` + `ci/dead-code-baseline` (tested by `ci/ratchet-check.sh`)**:
   - Runs `cargo check --locked --workspace --lib --bins --message-format=json` (without test targets) and fails if `dead_code` warnings exceed `ci/dead-code-baseline` (`0`).

## Reason
`ci/ratchet.sh clippy` compiles `--all-targets`, which includes unit tests and silences `dead_code` warnings on `pub(crate)` items called only from `#[cfg(test)]`; meanwhile, library visibility (`pub`) silences `dead_code` on unwired `Kernel` methods and event variants exercised only in unit tests. Enforcing both checks in `ci/fast.sh` makes unwired primitives fail on push instead of slipping through as "done".
