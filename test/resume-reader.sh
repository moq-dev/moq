#!/usr/bin/env bash
# Search every history of a resumed reader within its model's whole scopes, on every core.
# Weekly release gives `evicted`, `evicted_ordered`, `edited` and the `rest` a runner each. MOQ_RESUME_SEED
# replays the random walks of the scopes too large to search whole.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

sweep=model::resume::test::reader_model::sweep
edits=model::resume_model::history::sweep
case "${1:-}" in
    "") filter="test(/^$sweep::/) + test(/^$edits::/)" ;;
    evicted | evicted_ordered) filter="test(=$sweep::$1)" ;;
    rest) filter="test(/^$sweep::/) - test(/^$sweep::evicted/)" ;;
    edited) filter="test(/^$edits::/)" ;;
    *)
        echo "usage: $0 [evicted | evicted_ordered | edited | rest]" >&2
        exit 2
        ;;
esac
export MOQ_RESUME_SEED=${MOQ_RESUME_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
echo "Resume reader: MOQ_RESUME_SEED=$MOQ_RESUME_SEED"
# Release keeps the search quick; the checks stay on so it still catches what a debug run would.
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
# One at a time, since each takes every core.
just rs test -P sweep -p moq-net --release --features async --lib --run-ignored only --test-threads 1 \
    --success-output immediate -E "$filter"
