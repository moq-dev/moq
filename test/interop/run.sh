#!/usr/bin/env bash
# Select the local client matrix before starting the builds and wire checks.
set -euo pipefail

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)

wire=1
print=0
if [[ "${1:-}" == --changed ]]; then
    usage='usage: just test interop --changed BASE [--parallel|--serial] [--print-scope]'
    if [[ $# -lt 2 || -z "$2" || "$2" == -* ]]; then
        echo "$usage" >&2
        exit 2
    fi
    base="$2"
    shift 2
    for arg in "$@"; do
        [[ "$arg" == --parallel || "$arg" == --serial || "$arg" == --print-scope ]] || {
            echo "$usage" >&2
            exit 2
        }
    done
    changed=$(quest changed "$base")
    scope=$(python3 "$DIR/scope.py" <<<"$changed")
    # The mode, then the flags that select it.
    flags=()
    while IFS= read -r flag; do flags+=("$flag"); done <<<"$scope"
    case "${flags[0]}" in
        skip) exit 0 ;;
        rust) wire=0 ;;
    esac
    set -- "${flags[@]}" "$@"
    shift
fi

for arg in "$@"; do [[ "$arg" != --print-scope ]] || print=1; done
if [[ "$print" -eq 1 ]]; then
    echo "wire preflight=$wire"
    wire=0
fi

if [[ "$wire" -eq 1 ]]; then
    TIMEFORMAT='interop wire preflight: wall=%3Rs user=%3Us sys=%3Ss'
    time (
        cd "$WORKSPACE"
        uv run --no-project python sh/js/install.py frozen
        just rs test -p moq-net --lib \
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
