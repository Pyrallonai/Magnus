#!/bin/sh
# Self-test for ci/wiring-check.sh using a throwaway repository:
# proves that unwired event variants (including test-only emitters and match-arm
# patterns) and unwired `pub Kernel` methods fail, allowlisted items pass,
# stale allowlist entries fail once wired, and the ci/wiring-targets.txt checks
# (domain enum constructors, wire command senders, struct field readers) fail
# when a variant or field is unwired.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
fake=$(mktemp -d)
trap 'rm -rf "$fake"' EXIT
fail=0
targets=""
ui=""

run_case() {
  want=$1 name=$2 allow=$3 events=$4 extra_prod=$5 extra_test=$6
  repo=$fake/repo
  rm -rf "$repo"
  mkdir -p "$repo/ci" "$repo/crates/magnus/src/sub"
  cp "$root/ci/wiring-check.sh" "$repo/ci/"
  printf '%s' "$allow" > "$repo/ci/wiring-allowlist.txt"
  printf '%s' "$targets" > "$repo/ci/wiring-targets.txt"
  mkdir -p "$repo/desktop/ui"
  printf '%s\n' "$ui" > "$repo/desktop/ui/app.js"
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

# 10. Domain enum variant constructed only in tests fails; constructed in prod passes
targets="constructed crates/magnus/src/kernel.rs Status
"
run_case fail "test-only domain enum constructor" "" 'pub enum Ev { Wired }' "$k_wired
pub enum Status { Open, Done }
fn f() -> Status { Status::Open }
fn g(s: Status) { match s { Status::Done => {}, _ => {} } }" 'fn t() { let _ = Status::Done; }'
run_case pass "domain enum constructed in prod" "" 'pub enum Ev { Wired }' "$k_wired
pub enum Status { Open, Done }
fn f(x: bool) -> Status { if x { Status::Open } else { Status::Done } }" ""

# 11. Wire command variant handled in Rust but never sent fails; sent by UI passes
targets="wire crates/magnus/src/kernel.rs Op
"
op_prod="$k_wired
pub enum Op { Cancel, SendNow }
fn h(o: Op) { match o { Op::Cancel => {}, Op::SendNow => {} } }"
ui='send({ op: "cancel" });'
run_case fail "wire variant never sent" "" 'pub enum Ev { Wired }' "$op_prod" ""
ui='send({ op: "cancel" }); send({ op: "send_now" });'
run_case pass "wire variants all sent" "" 'pub enum Ev { Wired }' "$op_prod" ""
ui=""

# 12. Struct field read only in tests fails; read in UI passes
targets="struct crates/magnus/src/kernel.rs Report
"
st_prod="$k_wired
pub struct Report {
    pub ok: bool,
    pub pages: usize,
}
fn r(x: &Report) -> bool { x.ok }"
run_case fail "struct field without reader" "" 'pub enum Ev { Wired }' "$st_prod" 'fn t(x: &Report) { let _ = x.pages; }'
ui='const n = report.pages;'
run_case pass "struct field read by UI" "" 'pub enum Ev { Wired }' "$st_prod" ""
ui=""
targets=""

# 13. Missing target file fails
targets="struct crates/magnus/src/gone.rs Report
"
run_case fail "missing target file" "" 'pub enum Ev { Wired }' "$k_wired" ""
targets=""

[ $fail = 0 ] && echo "wiring-check: ok"
exit $fail
