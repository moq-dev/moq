#!/usr/bin/env bash
# TEMPORARY MIGRATION: a moq-cli 0.22.0-0.22.4 publisher ends each video group with an empty frame at
# the next group's start. A current subscriber reads its groups over moq-lite-07 without dropping one.
# Delete in 0.23 with clients/{rust/boundary.rs,js-native/boundary.ts}. Run by ../compat.sh.
#
#     PUB_BIN=moq SUB_BIN=interop-boundary RELAY_BIN=moq-relay boundary.sh direct|relay rust|js-native-node
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../../sh/local.sh" bash "$0" "$@"
fi
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../../.." && pwd)
# shellcheck source-path=SCRIPTDIR source=../../lib/harness.sh
source "$DIR/../../lib/harness.sh"
harness_begin wire-compat-boundary "$(harness_env PUB_BIN SUB_BIN RELAY_BIN)test/interop/compat/boundary.sh$(harness_argv "$@")"
topology="$1" reader="$2"

# Half-second groups with no B-frames, whose reordering suppresses the frame under test.
# shellcheck disable=SC2329  # reached from a function 'harness_spawn' invokes
publish() {
    ffmpeg -hide_banner -loglevel error -re -f lavfi -i testsrc=size=320x240:rate=30 \
        -an -c:v libx264 -profile:v baseline -preset ultrafast -pix_fmt yuv420p \
        -x264-params keyint=15:min-keyint=15:scenecut=0:repeat-headers=1 -f h264 - |
        "$PUB_BIN" "$@" --broadcast boundary import --linger 0s h264
}

harness_port boundary
address="127.0.0.1:$HARNESS_PORT"
case "$topology" in
    direct)
        # The CLI serves no fingerprint, so pin a certificate made here, short-lived as WebTransport requires.
        cert="$HARNESS_RUN/cert.pem" key="$HARNESS_RUN/key.pem"
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 10 -subj /CN=localhost \
            -addext subjectAltName=DNS:localhost,IP:127.0.0.1 -keyout "$key" -out "$cert" 2>"$HARNESS_RUN/openssl.log"
        fingerprint=$(openssl x509 -in "$cert" -outform der | sha256sum | cut -d' ' -f1)
        source=("https://$address/" boundary "$fingerprint")
        harness_spawn publisher "$HARNESS_RUN/publisher.log" publish --listen "$address" \
            --listen-version moq-lite-07 --auth-public "" --listen-tls-cert "$cert" --listen-tls-key "$key"
        ;;
    relay)
        source=("http://$address/" boundary)
        harness_spawn relay "$HARNESS_RUN/relay.log" "$RELAY_BIN" "$DIR/../../drain/relay.toml" \
            --listen "$address" --web-http-listen "$address"
        harness_ready "http://$address/certificate.sha256" 30 "$HARNESS_PID"
        harness_spawn publisher "$HARNESS_RUN/publisher.log" publish --connect "http://$address/" --connect-version moq-lite-07
        ;;
    *)
        echo "unknown topology: $topology" >&2
        exit 2
        ;;
esac

case "$reader" in
    rust) subscriber=("$SUB_BIN") ;;
    js-native-node) subscriber=(node --import tsx "$WORKSPACE/test/interop/clients/js-native/boundary.ts") ;;
    *)
        echo "unknown reader: $reader" >&2
        exit 2
        ;;
esac
cd "$WORKSPACE/test/interop/clients/js-native"
status=0
harness_spawn subscriber "$HARNESS_RUN/subscriber.log" timeout -k 3 60 "${subscriber[@]}" "${source[@]}"
harness_wait "$HARNESS_PID" || status=$?
if ! grep -q "boundary clean" "$HARNESS_RUN/subscriber.log"; then
    for log in subscriber publisher; do tail -n 20 "$HARNESS_RUN/$log.log" | sed "s/^/  $log: /" >&2; done
    exit 1
fi
exit "$status"
