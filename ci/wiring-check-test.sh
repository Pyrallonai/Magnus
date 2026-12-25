#!/bin/sh
# Self-test for ci/wiring-check.sh using a throwaway repository:
# proves that unwired event variants (including test-only emitters and match-arm
# patterns) and unwired `pub Kernel` methods fail, allowlisted items pass, and
# stale allowlist entries fail once wired.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
fake=$(mktemp -d)
trap 'rm -rf "$fake"' EXIT
fail=0

run_case() {
  want=$1 name=$2 allow=$3 events=$4 extra_prod=$5 extra_test=$6
  repo=$fake/repo
  rm -rf "$repo"
  mkdir -p "$repo/ci" "$repo/crates/magnus/src/sub"
  cp "$root/ci/wiring-check.sh" "$repo/ci/"
  printf '%s' "$allow" > "$repo/ci/wiring-allowlist.txt"
  printf '%s\n' "$events" > "$repo/crates/magnus/src/events.rs"
  printf '%s\n' "$extra_prod" > "$repo/crates/magnus/src/kernel.rs"
  printf '%s\n' "$extra_test" > "$repo/crates/magnus/src/kernel_tests.rs"
  if sh "$repo/ci/wiring-check.sh" > "$fake/out" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" != "$want" ]; then
    echo "FAIL: wiring $name: want $want, got $got" >&2
    cat "$fake/out" >&2
    fail=1
  fi
}

ev_base='pub enum Ev { Wired, Unwired }'
k_wired='impl Kernel { pub fn active(&self) { let _ = Ev::Wired; } } fn main_call(k: &Kernel) { k.active(); }'

# 1. All wired passes
run_case pass "all wired" "" 'pub enum Ev { Wired }' "$k_wired" ""

# 2. Event variant only constructed in *_tests.rs fails
run_case fail "test-only event emitter" "" "$ev_base" "$k_wired" 'fn t() { let _ = Ev::Unwired; }'

# 3. Event variant only matched in production match arm fails
run_case fail "match-arm-only event" "" "$ev_base" "$k_wired
fn apply(e: Ev) { match e { Ev::Wired => {}, Ev::Unwired => {} } }" ""

# 4. Event variant only constructed inside #[cfg(test)] block fails
run_case fail "cfg(test) inline event emitter" "" "$ev_base" "$k_wired
#[cfg(test)]
mod tests { fn t() { let _ = Ev::Unwired; } }" ""

# 5. Allowlisted unwired event passes
run_case pass "allowlisted event" "event Ev::Unwired # retired
" "$ev_base" "$k_wired" ""

# 6. Stale allowlist entry fails once wired
run_case fail "stale event allowlist" "event Ev::Wired # retired
" 'pub enum Ev { Wired }' "$k_wired" ""

# 7. Unwired pub Kernel method called only in tests fails
run_case fail "test-only pub Kernel method" "" 'pub enum Ev { Wired }' "$k_wired
impl Kernel { pub async fn orphan(&self) {} }" 'fn t(k: &Kernel) { let _ = k.orphan(); }'

# 8. Allowlisted pub Kernel method passes
run_case pass "allowlisted pub Kernel method" "kernel Kernel::orphan # gap
" 'pub enum Ev { Wired }' "$k_wired
impl Kernel { pub async fn orphan(&self) {} }" ""

# 9. Stale pub Kernel allowlist entry fails once called in prod
run_case fail "stale kernel allowlist" "kernel Kernel::active # gap
" 'pub enum Ev { Wired }' "$k_wired" ""

[ $fail = 0 ] && echo "wiring-check: ok"
exit $fail
