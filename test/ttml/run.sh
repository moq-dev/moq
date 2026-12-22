#!/usr/bin/env bash
# Publish the TTML fixture with `moq import fmp4` (unwrapped, then CMAF passthrough), check both
# catalogs list its `ttml` caption track, and check moq-watch selecting it draws the fixture's
# captions at their times, reading the hang catalog and then the MSF one.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"
harness_begin ttml 'just test ttml'
cd "$WORKSPACE"
cargo build --locked -p moq-relay -p moq-cli
harness_stage bin/moq-relay "$WORKSPACE/target/debug/moq-relay"
harness_stage bin/moq "$WORKSPACE/target/debug/moq"
uv run --no-project python sh/js/install.py frozen
(cd test/interop/clients/js && bunx vite build --outDir "$HARNESS_RUN/js-dist")

# Generated now, never committed, into this run's own directory.
just pub ttml "$HARNESS_RUN/fixture"

harness_port relay
URL="http://127.0.0.1:$HARNESS_PORT"
sed "s/4443/$HARNESS_PORT/g" "$DIR/relay.toml" >"$HARNESS_RUN/relay.toml"
harness_spawn relay "$HARNESS_RUN/relay.log" "$HARNESS_RUN/bin/moq-relay" "$HARNESS_RUN/relay.toml"
harness_ready "$URL/certificate.sha256" 30 "$HARNESS_PID"

# The fixture plays once in real time: its 90 s outlast the browser's sample window, and a TTML
# document's times are on the source clock, so a stream copy cannot loop it. A short
# -max_interleave_delta stops ffmpeg holding video back for the sparse text track. `$1` adds import
# flags.
# shellcheck disable=SC2329 # invoked by harness_spawn
publish_ttml() {
    ffmpeg -hide_banner -loglevel error -re -i "$HARNESS_RUN/fixture/ttml.mp4" -map 0 -c copy -max_interleave_delta 50000 \
        -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
        "$HARNESS_RUN/bin/moq" --connect "$URL" --connect-version moq-lite-07 --broadcast "$BROADCAST" import fmp4 "$@"
}

# The newest group of each catalog track once it lists the caption track, which opens with the
# first caption, two seconds into the fixture.
fetch_catalog() {
    for _ in $(seq 30); do
        if timeout 10 "$HARNESS_RUN/bin/moq" --log-level error --connect "$URL" --broadcast "$BROADCAST" \
            fetch "$1" >"$2" 2>>"$HARNESS_RUN/fetch.log" && grep -q ttml "$2"; then
            return 0
        fi
        sleep 1
    done
    echo "no $1 group listing a ttml track from $BROADCAST" >&2
    return 1
}

for mode in unwrapped passthrough; do
    args=()
    [[ $mode == passthrough ]] && args=(--cmaf)
    for catalog in hang msf; do
        # A broadcast per run, so each starts the fixture from its beginning.
        BROADCAST="ttml-$mode-$catalog.hang"
        harness_spawn "publisher-$mode-$catalog" "$HARNESS_RUN/publisher-$mode-$catalog.log" publish_ttml "${args[@]}"
        PUBLISHER=$HARNESS_PID
        fetch_catalog catalog.json "$HARNESS_RUN/catalog-$mode-$catalog.json"
        fetch_catalog catalog "$HARNESS_RUN/msf-$mode-$catalog.json"
        (cd test/interop/clients/js &&
            bun ttml.ts --url "$URL" --broadcast "$BROADCAST" --catalog "$catalog" \
                --hang "$HARNESS_RUN/catalog-$mode-$catalog.json" --msf "$HARNESS_RUN/msf-$mode-$catalog.json")
        harness_reap "$PUBLISHER"
    done
done
