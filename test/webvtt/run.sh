#!/usr/bin/env bash
# Publish a generated WebVTT fixture with `moq import fmp4` (unwrapped, then CMAF passthrough), check
# both catalogs list its `vtt` track in the `legacy` container, and check moq-watch selecting it draws
# each cue on time with its styling, placement and region, reading the hang catalog and then the MSF one.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"
harness_begin webvtt 'just test webvtt'
cd "$WORKSPACE"
# Two builds: a target selection such as `--example` limits a build to the selected targets, so
# one command would skip the relay and CLI binaries.
cargo build --locked -p moq-relay -p moq-cli
cargo build --locked -p moq-mux --example webvtt_fixture
harness_stage bin/moq-relay "$WORKSPACE/target/debug/moq-relay"
harness_stage bin/moq "$WORKSPACE/target/debug/moq"
harness_stage bin/webvtt_fixture "$WORKSPACE/target/debug/examples/webvtt_fixture"
uv run --no-project python sh/js/install.py frozen
(cd test/interop/clients/js && bunx vite build --outDir "$HARNESS_RUN/js-dist")

# Generated now, never committed: 30 s of one-second fragments, the caption track added per cue.
FIXTURE=$HARNESS_RUN/fixture
mkdir -p "$FIXTURE"
ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=640x360:rate=30 -t 30 \
    -c:v libx264 -pix_fmt yuv420p -bf 0 -g 30 -keyint_min 30 -sc_threshold 0 \
    -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000000 "$FIXTURE/video.mp4"

harness_port relay
URL="http://127.0.0.1:$HARNESS_PORT"
sed "s/4443/$HARNESS_PORT/g" "$DIR/relay.toml" >"$HARNESS_RUN/relay.toml"
harness_spawn relay "$HARNESS_RUN/relay.log" "$HARNESS_RUN/bin/moq-relay" "$HARNESS_RUN/relay.toml"
harness_ready "$URL/certificate.sha256" 30 "$HARNESS_PID"
# The generator loops the fixture in real time, keeping the stream live through the browser's whole
# sample window. `$1` adds import flags.
# shellcheck disable=SC2329 # invoked by harness_spawn
publish_webvtt() {
    "$HARNESS_RUN/bin/webvtt_fixture" "$FIXTURE/video.mp4" "$FIXTURE/cues.json" --loop |
        "$HARNESS_RUN/bin/moq" --connect "$URL" --connect-version moq-lite-07 --broadcast "$BROADCAST" import fmp4 "$@"
}

# The newest group of each catalog track once it lists the caption track.
fetch_catalog() {
    for _ in $(seq 30); do
        if timeout 10 "$HARNESS_RUN/bin/moq" --log-level error --connect "$URL" --broadcast "$BROADCAST" \
            fetch "$1" >"$2" 2>>"$HARNESS_RUN/fetch.log" && grep -q '"vtt"' "$2"; then
            return 0
        fi
        sleep 1
    done
    echo "no $1 group listing a vtt track from $BROADCAST" >&2
    return 1
}
for mode in unwrapped passthrough; do
    # A broadcast per mode, so the second never reads what the first left on the relay.
    BROADCAST="webvtt-$mode.hang"
    args=()
    [[ $mode == passthrough ]] && args=(--cmaf)
    harness_spawn "publisher-$mode" "$HARNESS_RUN/publisher-$mode.log" publish_webvtt "${args[@]}"
    PUBLISHER=$HARNESS_PID
    fetch_catalog catalog.json "$HARNESS_RUN/catalog-$mode.json"
    fetch_catalog catalog "$HARNESS_RUN/msf-$mode.json"
    for catalog in hang msf; do
        (cd test/interop/clients/js &&
            bun webvtt.ts --url "$URL" --broadcast "$BROADCAST" --catalog "$catalog" --cues "$FIXTURE/cues.json" \
                --hang "$HARNESS_RUN/catalog-$mode.json" --msf "$HARNESS_RUN/msf-$mode.json")
    done
    harness_reap "$PUBLISHER"
done
