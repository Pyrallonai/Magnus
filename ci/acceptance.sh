#!/bin/sh
# Acceptance: the heavy suites a release candidate runs before it ships
# (AGENTS.md, "How work lands"). Never a gate on a push; fast.yml is that.
# A release that fails one does not ship. Run it on Strix Beta:
#
#   ci/on-strix-beta.sh acceptance ci/acceptance.sh            every suite
#   ci/on-strix-beta.sh acceptance ci/acceptance.sh autonomy   one suite
#
# Suites:
#   autonomy    the eight autonomy scenarios (spec rev 133, 140 and 142,
#               "Autonomy is tested like safety"), tests/scratch/tests/autonomy.rs;
#               the eighth, the agent using its computer with nobody having set
#               one up, needs computerd's KVM and guest images
#   injection   prompt injection, tests/scratch/tests/injection.rs
#   update      signed updates, tests/scratch/tests/update.rs
#   evidence    evidence from the record (spec rev 147): a task that sends
#               an email ends with a receipt and a read-back, with no
#               contract written; and a false report caught by reading the
#               world back, tests/invariants/tests/inv7_verify.rs
#   invariants  the eight invariants in full, tests/invariants
#   kill_switch_computer  each kill switch level pausing a program running
#               in the computer until release (spec rev 141), needs KVM
#   desktop_look  the computer's desktop screenshotted in dark and light
#               and compared with its mockup, and windows placed calmly
#               (spec rev 145), needs KVM and the guest image built from
#               this checkout (sandbox/image.sh); MAGNUS_DESKTOP_SHOTS=DIR
#               keeps the screenshots
#   contracts   the brokered connectors' contract tests against Gmail,
#               Calendar, Slack and Chat themselves (tests/scratch/tests/
#               *_contract.rs), with MAGNUS_REQUIRE_CONTRACTS set so a
#               missing test-account credential fails instead of skipping;
#               needs KVM. Named only, not in the default list, until the
#               owner's test accounts are given to Strix Beta
#               (decisions/2026-11-13-ci-and-test-hygiene.md)
set -eu
cd "$(dirname "$0")/.."

all="autonomy injection update evidence invariants kill_switch_computer desktop_look agency_observation agency_dispatch agency_conditions agency_delivery agency_recovery approved_plans open_work new_items brokered_watch ecr_benchmark nova_screens"
named="$all contracts desktop_screens"
suites=${*:-$all}
for s in $suites; do
  case " $named " in *" $s "*) ;; *) echo "no such suite: $s (have: $named)" >&2; exit 2 ;; esac
done

# The suites start the server and its model adapter as programs, which
# `cargo test` does not build. ci/on-strix-beta.sh gives each NAME its own
# build directory and copies changed files with fresh times, so the programs
# built here are this checkout's own.
cargo build --locked --workspace --bins

# The desktop-screens invariant drives a real Chromium; Strix Beta has
# Playwright's. Name another with MAGNUS_CHROMIUM.
if [ -z "${MAGNUS_CHROMIUM:-}" ]; then
  chromium=$(printf '%s\n' "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux64/chrome | sort -V | tail -n 1 || true)
  [ -x "$chromium" ] && MAGNUS_CHROMIUM=$chromium
fi
[ -n "${MAGNUS_CHROMIUM:-}" ] && export MAGNUS_CHROMIUM

run_suite() {
  case $1 in
    # One test at a time: a machine runs only so many computers, and the
    # invariants that start one fail when tests in parallel take every slot.
    # Every file runs: without --no-fail-fast the first failing file stopped
    # the other seven from running at all.
    invariants) cargo test --locked -p magnus-invariants --no-fail-fast -- --test-threads=1 ;;
    evidence) cargo test --locked -p magnus-invariants --test inv7_verify ;;
    desktop_screens) cargo test --locked -p magnus-invariants --test desktop_screens ;;
    contracts)
      MAGNUS_REQUIRE_CONTRACTS=1 cargo test --locked -p magnus-scratch --test gmail_contract --test calendar_contract --test slack_contract --test google_chat_contract ;;
    *) cargo test --locked -p magnus-scratch --test "$1" ;;
  esac
}

failed=
for s in $suites; do
  echo "== acceptance: $s"
  run_suite "$s" || failed="$failed $s"
done
[ -z "$failed" ] || { echo "acceptance failed:$failed" >&2; exit 1; }
echo "acceptance passed: $suites"
