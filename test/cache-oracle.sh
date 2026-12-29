#!/usr/bin/env bash
# Nightly compares relays that cached against ones that did not over fresh random scripts; a
# failure prints its shrunk script and the settings that replay it. The scripts that found past bugs
# replay first.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_CACHE_SEED=${MOQ_CACHE_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_CACHE_CASES=${MOQ_CACHE_CASES:-3000}
export MOQ_CACHE_SEED MOQ_CACHE_CASES
export KIO_SIM_SCHEDULE=${KIO_SIM_SCHEDULE:-random} KIO_SIM_PROBE=${KIO_SIM_PROBE:-1}
echo "Cache oracle: KIO_SIM_SCHEDULE=$KIO_SIM_SCHEDULE KIO_SIM_PROBE=$KIO_SIM_PROBE MOQ_CACHE_SEED=$MOQ_CACHE_SEED MOQ_CACHE_CASES=$MOQ_CACHE_CASES"
# Release keeps the cases quick; the checks stay on so it still catches what a debug run would.
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
# Known failures keep their replays, so only a failing sweep leaves them behind.
TMPDIR=$(mktemp -d "${TMPDIR:-/tmp}/cache-oracle.XXXXXX")
export TMPDIR
# One failure does not hide the rest: every replay and the sweep run before this fails.
failed=0
oracle() {
    just rs test -P sweep --success-output final -p moq-net --release --test integration -E "$1" || failed=1
}
# Under these seeds the random schedule hit bugs that FIFO does not. The merge gate replays one of
# them, while this Nightly lane checks all three and the fresh sweep under the requested seed.
for seed in 206 1759502628 272207215 "$MOQ_CACHE_SEED"; do
    echo "Cache oracle: replaying found bugs with KIO_SIM_SEED=$seed"
    KIO_SIM_SEED=$seed oracle 'test(/^cache_oracle::found_bugs_stay_fixed::/)'
done
oracle 'test(/^cache_oracle::a_/)'
[[ $failed == 0 ]] || exit 1
rm -rf "$TMPDIR"
