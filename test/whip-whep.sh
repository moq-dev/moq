#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source-path=SCRIPTDIR source=lib/harness.sh
source test/lib/harness.sh
harness_begin whip-whep "just test whip-whep"

cargo build --locked -p moq-cli -p moq-relay
for bin in moq moq-relay; do
    harness_stage "$bin" "${CARGO_TARGET_DIR:-target}/debug/$bin"
done
uv run --no-project python sh/js/install.py frozen

harness_port relay
addr="127.0.0.1:$HARNESS_PORT"
relay="http://$addr"
harness_spawn relay "$HARNESS_RUN/relay.log" "$HARNESS_RUN/moq-relay" test/stream-credit/relay.toml \
    --listen "$addr" --web-http-listen "$addr"
harness_ready "$relay/certificate.sha256" 30 "$HARNESS_PID"

for engine in chromium firefox; do
    case "$engine" in
        chromium) udp=(--udp-bind 127.0.0.1:0) ;;
        # Firefox needs the routed candidate from the default dual-stack bind.
        firefox) udp=() ;;
    esac
    urls=()
    for role in import export; do
        harness_port "$engine-$role"
        addr="127.0.0.1:$HARNESS_PORT"
        url="http://$addr/$engine.hang"
        harness_spawn "$engine-$role" "$HARNESS_RUN/$engine-$role.log" "$HARNESS_RUN/moq" \
            --connect "$relay" --broadcast "$engine.hang" "$role" webrtc --listen "$addr" \
            "${udp[@]}" --cors-origin "$relay"
        # The signaling listeners have no GET route. Wait for the CORS preflight.
        curl -fs --retry-connrefused --retry 5 --max-time 5 -X OPTIONS "$url"
        urls+=("$url")
    done
    harness_spawn "$engine" - timeout 45 bun test/interop/clients/js/whip-whep.ts "$engine" "$relay" "${urls[@]}"
    harness_wait "$HARNESS_PID"
done
