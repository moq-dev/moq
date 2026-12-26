#!/usr/bin/env bash
# Nightly compares relays that cached against ones that did not over fresh random scripts; a
# failure prints its shrunk script and the settings that replay it.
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
just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(/^cache_oracle::a_/)'
rm -rf "$TMPDIR"
