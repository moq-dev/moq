#!/usr/bin/env bash
# Select the local client matrix before starting the builds and wire checks.
set -euo pipefail

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)

wire=1
if [[ "${1:-}" == --changed ]]; then
    if [[ $# -lt 2 || -z "$2" || "$2" == -* || $# -gt 3 ||
        (${3:-} != --parallel && ${3:-} != --serial && $# -eq 3) ]]; then
        echo 'usage: just test interop --changed BASE [--parallel|--serial]' >&2
        exit 2
    fi
    changed=$(quest changed "$2")
    shift 2
    pub=rust sub=rust
    full=
    while IFS= read -r path; do
        case "$path" in
            "" | README.md | doc/*.md | quest/*.md) continue ;;
            py/* | test/interop/clients/python/*) client=python ;;
            go/* | test/interop/clients/go/*) client=go ;;
            kt/* | test/interop/clients/kt/*) client=kt ;;
            swift/* | test/interop/clients/swift/*) client=swift ;;
            cpp/moq/FFI_VERSION | cpp/moq/cmake/moq-ffi.cmake | rs/libmoq/native-libs/*)
                full="$path"
                break
                ;;
            cpp/* | test/interop/clients/cpp/*) client=cpp ;;
            js/watch/* | js/publish/* | js/browser/src/ui/* | js/browser/src/video/* | test/interop/clients/js/*) client=js ;;
            rs/libmoq/* | test/interop/clients/c/*) client=c ;;
            rs/moq-gst/*) client=gst ;;
            *)
                full="$path"
                break
                ;;
        esac
        case "$client" in
            c | gst) ;;
            *) [[ ",$pub," == *",$client,"* ]] || pub+=",$client" ;;
        esac
        [[ ",$sub," == *",$client,"* ]] || sub+=",$client"
    done <<<"$changed"
    if [[ -n "$full" ]]; then
        echo "interop scope: full matrix ($full)"
        set -- --all "$@"
    elif [[ "$sub" == rust ]]; then
        echo 'interop scope: no client changes'
        exit 0
    else
        echo "interop scope: publishers=$pub subscribers=$sub"
        wire=0
        set -- --publishers "$pub" --subscribers "$sub" "$@"
    fi
fi

if [[ "$wire" -eq 1 ]]; then
    TIMEFORMAT='interop wire preflight: wall=%3Rs user=%3Us sys=%3Ss'
    time (
        cd "$WORKSPACE"
        uv run --no-project python sh/js/install.py frozen
        just rs test -p moq-net --features moq-net/async --lib \
            auth_unsupported_interop \
            ietf_compression_fallback_interop \
            ietf_datagram_interop \
            ietf_track_status_interop \
            ietf_range_updates_interop \
            tracks_interop \
            meta_interop \
            frame_resume_interop \
            varint_interop \
            --run-ignored all
    )
fi
exec "$DIR/interop.sh" "$@"
