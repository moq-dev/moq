#!/usr/bin/env bash
# Nightly runs fresh schedules over each mesh; the printed settings replay a failing one.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_FAULT_SEED=${MOQ_FAULT_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_FAULT_CASES=${MOQ_FAULT_CASES:-4096}
export MOQ_FAULT_SEED MOQ_FAULT_CASES
# One mesh, by the protocol between its relays, or both.
case ${MOQ_FAULT_MESH:-} in
    "") meshes='/^fault_schedules::schedules_hold_the_invariants/' ;;
    moq-lite-07) meshes='=fault_schedules::schedules_hold_the_invariants' ;;
    kixel-00-wip) meshes='=fault_schedules::schedules_hold_the_invariants_over_kixel' ;;
    *) echo "MOQ_FAULT_MESH=$MOQ_FAULT_MESH: not moq-lite-07 or kixel-00-wip" >&2 && exit 2 ;;
esac
echo "Fault schedules: MOQ_FAULT_SEED=$MOQ_FAULT_SEED MOQ_FAULT_CASE=${MOQ_FAULT_CASE:-0} MOQ_FAULT_CASES=$MOQ_FAULT_CASES"
# Release keeps the schedules quick; the checks stay on so it still catches what a debug run would.
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
# Known failures keep their replays, so only a failing sweep leaves them behind.
TMPDIR=$(mktemp -d "${TMPDIR:-/tmp}/fault-schedules.XXXXXX")
export TMPDIR
just rs test -P sweep --success-output final -p moq-relay --release --features test-support --test integration -E "test($meshes)"
rm -rf "$TMPDIR"
