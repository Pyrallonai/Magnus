#!/bin/sh
# Ratchets for rules the code already breaks: new code must pass, and the
# existing count may only fall. The baselines are committed beside this file.
#   ci/ratchet.sh size     no source .rs file over 800 lines unless it is in ci/oversize.txt at its current length;
#                          test files (a tests/ directory, *_tests.rs, *_test.rs) are exempt (decisions/2026-11-24-tests-have-no-line-limit.md)
#                          every .rs file in the repository, the desktop app's among them
#   ci/ratchet.sh clippy   clippy warnings (unwrap and expect among them) do not exceed ci/clippy-baseline
#   ci/ratchet.sh clippy-desktop
#                          the same for the desktop app (desktop/src-tauri), a Cargo workspace of its
#                          own, against ci/clippy-baseline-desktop; it needs Tauri's Linux libraries
#                          (ci/desktop-libs.sh), so the fast tier runs it in its desktop part
#   ci/ratchet.sh retired  every retired concept in ci/retired.txt is counted in the source (each line and each
#                          file path that names it) and must equal its count in ci/retired-baseline: adding one
#                          fails, and removing one is recorded by lowering the baseline in the same commit, so
#                          the count only falls, to zero (decisions/2026-11-28-replaced-means-removed.md)
set -eu
cd "$(dirname "$0")/.."

# clippy BASELINE [CARGO ARGS...]: one workspace's warnings against its baseline.
clippy() {
  baseline=$1
  shift
  out=$TMPDIR_RATCHET/clippy.json
  err=$TMPDIR_RATCHET/clippy.err
  # Fails closed: a clippy that did not run, did not finish its build, or
  # wrote no readable message stream is a failure, never zero warnings.
  status=0
  cargo clippy --locked "$@" --all-targets --message-format=json > "$out" 2> "$err" || status=$?
  if ! jq -e -s 'any(.[]; .reason == "build-finished" and .success == true)' "$out" > /dev/null 2>&1; then
    jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" 2>/dev/null | head -40 || true
    tail -n 40 "$err" >&2 || true
    echo "clippy did not finish a successful build (exit $status), or its output is not cargo's JSON" >&2
    exit 1
  fi
  [ "$status" -eq 0 ] || { tail -n 40 "$err" >&2 || true; echo "clippy exited $status" >&2; exit 1; }
  errors=$(jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" | wc -l)
  if [ "$errors" -gt 0 ]; then
    jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" | head -40
    echo "clippy or the build reports errors" >&2
    exit 1
  fi
  # One per warning and place; a warning with no place counts once per text.
  # rustc's "N warnings emitted" summary is not a warning of its own.
  count=$(jq -r 'select(.reason == "compiler-message" and .message.level == "warning")
    | select(.message.message | test("^[0-9]+ warnings? emitted") | not)
    | if (.message.spans | length) > 0
      then "\(.message.code.code // "none") \(.message.spans[0].file_name):\(.message.spans[0].line_start)"
      else "\(.message.code.code // "none") nowhere: \(.message.message)" end' "$out" | sort -u | wc -l)
  if [ ! -f "$baseline" ]; then
    echo "no baseline ($baseline): clippy warnings = $count" >&2
    exit 1
  fi
  base=$(cat "$baseline")
  echo "clippy warnings: $count (baseline $base, $baseline)"
  [ "$count" -le "$base" ] || { echo "clippy warnings rose above the baseline" >&2; exit 1; }
}

# dead_code BASELINE [CARGO ARGS...]: non-test dead_code warnings on --lib --bins
# against its baseline. Unlike clippy (--all-targets), compiling without test
# targets catches pub(crate)/private items called only from #[cfg(test)].
dead_code() {
  baseline=$1
  shift
  out=$TMPDIR_RATCHET/dead-code.json
  err=$TMPDIR_RATCHET/dead-code.err
  status=0
  cargo check --locked "$@" --lib --bins --message-format=json > "$out" 2> "$err" || status=$?
  if ! jq -e -s 'any(.[]; .reason == "build-finished" and .success == true)' "$out" > /dev/null 2>&1; then
    jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" 2>/dev/null | head -40 || true
    tail -n 40 "$err" >&2 || true
    echo "dead-code check did not finish a successful build (exit $status), or its output is not cargo's JSON" >&2
    exit 1
  fi
  [ "$status" -eq 0 ] || { tail -n 40 "$err" >&2 || true; echo "cargo check exited $status" >&2; exit 1; }
  errors=$(jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" | wc -l)
  if [ "$errors" -gt 0 ]; then
    jq -r 'select(.reason == "compiler-message" and .message.level == "error") | .message.rendered' "$out" | head -40
    echo "cargo check reports errors" >&2
    exit 1
  fi
  list=$TMPDIR_RATCHET/dead-code.list
  jq -r 'select(.reason == "compiler-message" and .message.level == "warning" and .message.code.code == "dead_code")
    | if (.message.spans | length) > 0
      then "\(.message.spans[0].file_name):\(.message.spans[0].line_start) \(.message.message)"
      else "nowhere: \(.message.message)" end' "$out" | sort -u > "$list"
  count=$(wc -l < "$list" | tr -d ' ')
  if [ ! -f "$baseline" ]; then
    echo "no baseline ($baseline): dead_code warnings = $count" >&2
    exit 1
  fi
  base=$(cat "$baseline")
  echo "non-test dead_code warnings: $count (baseline $base, $baseline)"
  if [ "$count" -gt "$base" ]; then
    cat "$list" >&2
    echo "non-test dead_code warnings rose above the baseline" >&2
    exit 1
  fi
}

# Each retired concept's count against its baseline. The record of why
# (decisions/, docs/, DECISIONS.md, PROGRESS.md), the invariant tests (the
# owner's) and these lists are not counted. A term's exempt paths are the
# event readers its retired kinds keep (event kinds are never deleted).
retired() {
  files=$TMPDIR_RATCHET/retired.files
  out=$TMPDIR_RATCHET/retired.out
  list=$TMPDIR_RATCHET/retired.list
  : > "$out"
  { git ls-files; git ls-files --others --exclude-standard; } | sort -u \
    | grep -Ev '^(decisions/|docs/|DECISIONS\.md$|PROGRESS\.md$|ci/retired|ci/wiring-allowlist\.txt$|tests/invariants/)' \
    | while IFS= read -r f; do [ -f "$f" ] && printf '%s\n' "$f"; done > "$files"
  # Fields are split on " | " (a pattern's own | has no spaces round it) and
  # passed on split by the unit separator, which no field holds.
  us=$(printf '\037')
  grep -Ev '^[[:space:]]*(#|$)' ci/retired.txt | awk -F ' [|] ' -v us="$us" '{ print $1 us $2 us $3 }' \
    | while IFS=$us read -r name pattern exempt; do
    scan=$files
    if [ "$exempt" != "-" ]; then
      grep -Ev "$exempt" "$files" > "$list" || true
      scan=$list
    fi
    lines=$(tr '\n' '\0' < "$scan" | xargs -0r grep -IPHc -- "$pattern" 2>/dev/null | awk -F: '{ n += $NF } END { print n + 0 }')
    paths=$(grep -Pc -- "$pattern" "$scan" || true)
    printf '%s %s\n' "$name" $((lines + paths)) >> "$out"
  done
  awk 'FILENAME == ARGV[1] { base[$1] = $2; next }
       !($1 in base) { printf "retired %s: %d left and no baseline: add \"%s %d\" to ci/retired-baseline\n", $1, $2, $1, $2; bad = 1; next }
       $2 > base[$1] { printf "retired %s rose to %d (baseline %d): something new uses a retired name; remove it, do not add to it (ci/retired.txt says what replaced it)\n", $1, $2, base[$1]; bad = 1; next }
       $2 < base[$1] { printf "retired %s fell to %d (baseline %d): lower ci/retired-baseline to %d in this commit\n", $1, $2, base[$1], $2; bad = 1; next }
       { printf "retired %s: %d left\n", $1, $2 }
       END { exit bad }' ci/retired-baseline "$out"
}

# Always-offered tool specs + base prompt byte budget against ci/token-budget-baseline.
# Fails fast CI if new tool specs or prompt prose silently inflate the per-call token floor.
tokens() {
  baseline="ci/token-budget-baseline"
  [ -f "$baseline" ] || { echo "missing $baseline" >&2; exit 1; }
  python3 -I - "$baseline" <<'PY'
import json, pathlib, sys

baseline_path = pathlib.Path(sys.argv[1])
limits = {}
for line in baseline_path.read_text().splitlines():
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    k, v = line.split()
    limits[k] = int(v)

snap = json.loads(pathlib.Path("crates/magnus/src/tool_specs.snapshot.json").read_text())
always = (
    snap["lists"]["builtin sandbox=false search=true browser=false computer=false"]
    + snap["lists"]["chat"]
    + snap["lists"]["find_tools"]
)
measured = {
    "always_tools_bytes": sum(len(snap["specs"][k].encode("utf-8")) for k in always if k in snap["specs"]),
    "chat_prompt_bytes": pathlib.Path("crates/magnus/instructions/identity.md").stat().st_size,
    "agent_prompt_bytes": pathlib.Path("crates/magnus/instructions/identity.md").stat().st_size,
}

bad = False
for k, val in measured.items():
    lim = limits.get(k)
    if lim is None:
        print(f"token budget {k}: {val} bytes (missing from {baseline_path})", file=sys.stderr)
        bad = True
    elif val > lim:
        print(f"token budget {k} grew to {val} bytes (baseline {lim}): trim tools/prompt or explicitly update {baseline_path}", file=sys.stderr)
        bad = True
    else:
        print(f"token budget {k}: {val} bytes (baseline {lim})")

sys.exit(1 if bad else 0)
PY
}

TMPDIR_RATCHET=$(mktemp -d)
trap 'rm -rf "$TMPDIR_RATCHET"' EXIT HUP INT TERM

case "${1:-}" in
size)
  limit=800
  now=$TMPDIR_RATCHET/size.now
  # Tracked files and new ones not yet added (but not ignored ones).
  { git ls-files '*.rs'; git ls-files --others --exclude-standard '*.rs'; } | sort -u \
    | grep -Ev '(^|/)tests/|_tests?\.rs$' \
    | while IFS= read -r f; do [ -f "$f" ] && printf '%s\0' "$f"; done \
    | xargs -0r wc -l | awk -v lim="$limit" '$2 != "total" && $1 > lim { print $2, $1 }' | sort > "$now"
  # A file in ci/oversize.txt may not grow above its baseline; shrinking is allowed.
  # The baseline is told apart by name, not by NR == FNR, which an empty
  # ci/oversize.txt makes true for every file over the limit too.
  awk -v lim="$limit" 'FILENAME == ARGV[1] { base[$1] = $2; next }
       { seen[$1] = 1 }
       !($1 in base) { printf "new file over the limit: %s (%d lines)\n", $1, $2; bad = 1 }
       ($1 in base) && $2 > base[$1] { printf "%s grew: %d lines, baseline %d\n", $1, $2, base[$1]; bad = 1 }
       END { exit bad }' ci/oversize.txt "$now"
  ;;
clippy)
  clippy ci/clippy-baseline --workspace
  ;;
clippy-desktop)
  clippy ci/clippy-baseline-desktop --manifest-path desktop/src-tauri/Cargo.toml
  ;;
dead-code)
  dead_code ci/dead-code-baseline --workspace
  ;;
retired)
  retired
  ;;
tokens)
  tokens
  ;;
*)
  echo "usage: ci/ratchet.sh size|clippy|clippy-desktop|dead-code|retired|tokens" >&2
  exit 2
  ;;
esac
