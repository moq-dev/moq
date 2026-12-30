#!/usr/bin/env bash
# Publish the CEA-608 fixture with `moq import fmp4` (unwrapped, then CMAF passthrough), check both
# catalogs list the extracted cea608 CC1 track, and check moq-watch selecting it draws the fixture's
# captions at their times, reading the hang catalog and then the MSF one. Then publish a clip that ends
# with its last caption still up, and check the player draws it until the track's declared end.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"
harness_begin cc608 'just test cc608'
cd "$WORKSPACE"
cargo build --locked -p moq-relay -p moq-cli
harness_stage bin/moq-relay "$WORKSPACE/target/debug/moq-relay"
harness_stage bin/moq "$WORKSPACE/target/debug/moq"
uv run --no-project python sh/js/install.py frozen
(cd test/interop/clients/js && bunx vite build --outDir "$HARNESS_RUN/js-dist")

# Generated now, never committed, into this run's own directory: the recipe also checks it against
# ffmpeg's 608 decoder.
just pub cc608 "$HARNESS_RUN/fixture"

harness_port relay
URL="http://127.0.0.1:$HARNESS_PORT"
sed "s/4443/$HARNESS_PORT/g" "$DIR/relay.toml" >"$HARNESS_RUN/relay.toml"
harness_spawn relay "$HARNESS_RUN/relay.log" "$HARNESS_RUN/bin/moq-relay" "$HARNESS_RUN/relay.toml"
harness_ready "$URL/certificate.sha256" 30 "$HARNESS_PID"
# The loop keeps the stream live through the browser's whole sample window. `$1` adds import flags.
# Publisher and player both speak lite-07, whose SUBSCRIBE_SKIP carries each caption pause.
# shellcheck disable=SC2329 # invoked by harness_spawn
publish_cc608() {
    ffmpeg -hide_banner -loglevel error -re -stream_loop -1 -i "$HARNESS_RUN/fixture/cc608-avc1.mp4" -c copy \
        -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
        "$HARNESS_RUN/bin/moq" --connect "$URL" --connect-version moq-lite-07 --broadcast "$BROADCAST" import fmp4 "$@"
}

# The newest group of each catalog track once it lists the caption track, which opens with the
# first caption, two seconds into the fixture.
fetch_catalog() {
    for _ in $(seq 30); do
        if timeout 10 "$HARNESS_RUN/bin/moq" --log-level error --connect "$URL" --broadcast "$BROADCAST" \
            fetch "$1" >"$2" 2>>"$HARNESS_RUN/fetch.log" && grep -q cea608 "$2"; then
            return 0
        fi
        sleep 1
    done
    echo "no $1 group listing a cea608 track from $BROADCAST" >&2
    return 1
}
# A clip played once whose last caption nothing erases, so only the finished track's end takes it down.
ffmpeg -hide_banner -v warning -y -f lavfi -i testsrc2=size=320x180:rate=30 -t 30 -an \
    -c:v libx264 -bf 0 -g 30 -keyint_min 30 -sc_threshold 0 -bsf:v h264_mp4toannexb -f h264 "$HARNESS_RUN/tail-base.h264"
printf '%s\n' '2 5 that that nation might live.' '20 - It is altogether fitting' >"$HARNESS_RUN/tail.txt"
bun test/cc608/inject.ts "$HARNESS_RUN/tail-base.h264" "$HARNESS_RUN/tail.h264" --script "$HARNESS_RUN/tail.txt"
ffmpeg -hide_banner -v warning -y -i "$HARNESS_RUN/tail.h264" -c copy \
    -bsf:v 'setts=pts=N/(30*TB):dts=N/(30*TB),filter_units=remove_types=7|8' -tag:v avc1 "$HARNESS_RUN/tail.mp4"
# shellcheck disable=SC2329 # invoked by harness_spawn
publish_tail() {
    ffmpeg -hide_banner -loglevel error -re -i "$HARNESS_RUN/tail.mp4" -c copy \
        -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - |
        "$HARNESS_RUN/bin/moq" --connect "$URL" --connect-version moq-lite-07 --broadcast "$BROADCAST" import fmp4
}
BROADCAST="cc608-tail.hang"
harness_spawn publisher-tail "$HARNESS_RUN/publisher-tail.log" publish_tail
TAIL_PUBLISHER=$HARNESS_PID
# Beside the looping checks, since each takes as long as its clip.
(
    fetch_catalog catalog.json "$HARNESS_RUN/catalog-tail.json"
    cd test/interop/clients/js
    bun cc608.ts --url "$URL" --broadcast "$BROADCAST" --tail --hang "$HARNESS_RUN/catalog-tail.json"
) &
TAIL=$!

for mode in unwrapped passthrough; do
    # A broadcast per mode, so the second never reads what the first left on the relay.
    BROADCAST="cc608-$mode.hang"
    args=()
    [[ $mode == passthrough ]] && args=(--cmaf)
    harness_spawn "publisher-$mode" "$HARNESS_RUN/publisher-$mode.log" publish_cc608 "${args[@]}"
    PUBLISHER=$HARNESS_PID
    fetch_catalog catalog.json "$HARNESS_RUN/catalog-$mode.json"
    fetch_catalog catalog "$HARNESS_RUN/msf-$mode.json"
    for catalog in hang msf; do
        (cd test/interop/clients/js &&
            bun cc608.ts --url "$URL" --broadcast "$BROADCAST" --catalog "$catalog" \
                --hang "$HARNESS_RUN/catalog-$mode.json" --msf "$HARNESS_RUN/msf-$mode.json")
    done
    harness_reap "$PUBLISHER"
done
wait "$TAIL"
harness_reap "$TAIL_PUBLISHER"
