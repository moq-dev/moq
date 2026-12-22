#!/usr/bin/env bash
# Bulk 1:1 streams beside a 4K live fanout through two chained relays, once with an ample edge
# cache pool and once with one tighter than the live tails it holds. See README.md.
#
#   moq-bench (live fanout + origin viewers, bulk publishers) -> origin relay
#       -> edge relay -> moq-bench (edge viewers, late joiners, bulk readers)
set -euo pipefail

MIXED_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$MIXED_DIR/../.." && pwd)

# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$MIXED_DIR/../lib/harness.sh"

RERUN="$(harness_env MIXED_PROFILE RELAY_BIN BENCH_BIN MIXED_CPUS)just test mixed-cache$(harness_argv "$@")"

PROFILE="${MIXED_PROFILE:-release}"
RELAY="${RELAY_BIN:-}"
BENCH="${BENCH_BIN:-}"
# Both binaries refuse an environment variable under `MOQ_` they don't know.
unset RELAY_BIN BENCH_BIN
# Cores every process is pinned to: the host is shared, so the run takes a few, not all.
CPUS="${MIXED_CPUS:-0-7}"

SECONDS_RUN=60
WARMUP=15
# The edge pool of the tight run, below what the live tails alone hold (README.md).
TIGHT=24MiB
AMPLE=4GiB
# The live fanout: 60 fps of 42 kB frames is about 20 Mbit/s, two-second groups.
LIVE_FRAME=42000
LIVE_GROUP=119
LIVE_ORIGIN=3
LIVE_EDGE=3
JOINERS=8
# Bulk: single-subscriber tracks of 64 KiB frames in 32 MiB groups.
BULK=4
BULK_FPS=160
BULK_FRAME=65536
BULK_GROUP=511
SCENARIOS="ample tight"

value() {
    if [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]]; then
        echo "error: $1 requires a positive whole number" >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --seconds)
            value "$@"
            SECONDS_RUN="$2"
            shift 2
            ;;
        --warmup)
            value "$@"
            WARMUP="$2"
            shift 2
            ;;
        --bulk)
            value "$@"
            BULK="$2"
            shift 2
            ;;
        --bulk-fps)
            value "$@"
            BULK_FPS="$2"
            shift 2
            ;;
        --joiners)
            value "$@"
            JOINERS="$2"
            shift 2
            ;;
        --tight)
            [[ $# -ge 2 && -n "$2" ]] || {
                echo "error: --tight requires a size" >&2
                exit 2
            }
            TIGHT="$2"
            shift 2
            ;;
        --scenario)
            [[ $# -ge 2 && ("$2" == ample || "$2" == tight) ]] || {
                echo "error: --scenario takes ample or tight" >&2
                exit 2
            }
            SCENARIOS="$2"
            shift 2
            ;;
        *)
            echo "unknown arg: $1" >&2
            exit 2
            ;;
    esac
done

if ((WARMUP * 2 >= SECONDS_RUN)); then
    echo "error: --warmup ($WARMUP) must be under half of --seconds ($SECONDS_RUN): the joiners arrive after it" >&2
    exit 2
fi

for tool in cargo curl python3 taskset; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "error: $tool not found; run inside 'nix develop'" >&2
        exit 1
    }
done

harness_begin mixed-cache "$RERUN"

# ── build ───────────────────────────────────────────────────────────────────
if [[ -z "$RELAY" || -z "$BENCH" ]]; then
    echo "building moq-relay + moq-bench ($PROFILE)..."
    (cd "$WORKSPACE" && cargo build --locked --profile "$PROFILE" -p moq-relay -p moq-bench)
    TARGET_BASE=$(cargo metadata --format-version 1 --manifest-path "$WORKSPACE/Cargo.toml" --no-deps |
        sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
    out="$PROFILE"
    [[ "$PROFILE" == dev ]] && out=debug
    [[ -n "$RELAY" ]] || RELAY="$TARGET_BASE/$out/moq-relay"
    [[ -n "$BENCH" ]] || BENCH="$TARGET_BASE/$out/moq-bench"
fi
harness_stage bin/moq-relay "$RELAY"
harness_stage bin/moq-bench "$BENCH"
RELAY="$HARNESS_RUN/bin/moq-relay"
BENCH="$HARNESS_RUN/bin/moq-bench"

VERSION=moq-lite-07
# The edge's cache events (boards, flights, refresh asks) are debug events counted from its log.
RELAY_LOG="info,moq_net::cache=debug"

relay_config() {
    local port="$1" internal="$2" capacity="$3" upstream="${4:-}"
    cat <<EOF
[log]
level = "info"

[listen]
bind = "127.0.0.1:$port"
tls.generate = ["localhost", "127.0.0.1"]
version = ["$VERSION"]

[connect]
tls.insecure = true
version = ["$VERSION"]

[web.http]
listen = "127.0.0.1:$port"

[internal]
listen = "127.0.0.1:$internal"

[auth]
public = ""

[cache]
capacity = "$capacity"
headroom = "none"

# Media byte totals on /metrics, without publishing a stats broadcast.
[stats]
mode = "aggregate"
EOF
    if [[ -n "$upstream" ]]; then
        printf '\n[cluster]\nconnect = [{ url = "https://127.0.0.1:%s/", upstream = true }]\n' "$upstream"
    fi
}

# Each bench process dials from a port of its own, which names its sessions in the relays'
# logs (`roles.json`): every connection of one process shares its socket. Its arrival lines
# (first frame, stalls, groups lost before the first frame) are debug events.
bench() {
    local label="$1" url="$2" duration="$3" port="${BENCH_PORTS[$1]}"
    shift 3
    harness_spawn "$label" "$DIR/$label.log" taskset -c "$CPUS" env "RUST_LOG=info,moq_bench::arrivals=debug" "$BENCH" \
        --connect "$url" --connect-version "$VERSION" --connect-bind "127.0.0.1:$port" \
        --duration "${duration}s" --report 1s --output "$DIR/$label.jsonl" "$@"
}

ROLES=(live-origin bulk-pub bulk-sub live-edge joiners)
declare -A BENCH_PORTS

scenario() {
    local name="$1" capacity="$2"
    DIR="$HARNESS_RUN/$name"
    mkdir "$DIR"
    echo "── $name: edge cache capacity $capacity ──"

    harness_ports "$name" $((4 + ${#ROLES[@]}))
    local origin_port="${HARNESS_BATCH[0]}" origin_internal="${HARNESS_BATCH[1]}"
    local edge_port="${HARNESS_BATCH[2]}" edge_internal="${HARNESS_BATCH[3]}"
    local i roles="{"
    for i in "${!ROLES[@]}"; do
        BENCH_PORTS[${ROLES[$i]}]="${HARNESS_BATCH[$((4 + i))]}"
        roles+="\"${HARNESS_BATCH[$((4 + i))]}\": \"${ROLES[$i]}\", "
    done
    echo "${roles%, }}" >"$DIR/roles.json"

    relay_config "$origin_port" "$origin_internal" "$AMPLE" >"$DIR/origin.toml"
    relay_config "$edge_port" "$edge_internal" "$capacity" "$origin_port" >"$DIR/edge.toml"

    harness_spawn origin "$DIR/origin.log" taskset -c "$CPUS" env "RUST_LOG=$RELAY_LOG" "$RELAY" "$DIR/origin.toml"
    local origin_pid="$HARNESS_PID"
    harness_ready "http://127.0.0.1:$origin_port/certificate.sha256" 30 "$origin_pid" || {
        echo "error: origin relay never became ready" >&2
        tail -n 40 "$DIR/origin.log" >&2
        return 1
    }
    harness_spawn edge "$DIR/edge.log" taskset -c "$CPUS" env "RUST_LOG=$RELAY_LOG" "$RELAY" "$DIR/edge.toml"
    local edge_pid="$HARNESS_PID"
    harness_ready "http://127.0.0.1:$edge_port/certificate.sha256" 30 "$edge_pid" || {
        echo "error: edge relay never became ready" >&2
        tail -n 40 "$DIR/edge.log" >&2
        return 1
    }
    local origin="http://127.0.0.1:$origin_port" edge="http://127.0.0.1:$edge_port"
    harness_endpoint "$name-origin" "$origin"
    harness_endpoint "$name-edge" "$edge"

    local tail=$((SECONDS_RUN + 5))
    # A live viewer starts up to its budget behind live, at the start of a group up to two
    # seconds older still, so a budget of two groups keeps its catch-up from skipping a group:
    # a lost group is one the relay failed.
    local budget=4s
    # Publishers, with the live fanout's origin viewers, run past every reader.
    bench live-origin "$origin" "$tail" --name live --fanout cam --connections $((LIVE_ORIGIN + 1)) \
        --fps 60 --frame-size "$LIVE_FRAME" --group-size "$LIVE_GROUP" --startup 1s --max-delay "$budget"
    local pids=("$HARNESS_PID")
    bench bulk-pub "$origin" "$tail" --name bulk --connections "$BULK" --broadcasts 1 --subscribe 0 \
        --fps "$BULK_FPS" --frame-size "$BULK_FRAME" --group-size "$BULK_GROUP" --startup 1s
    pids+=("$HARNESS_PID")
    # One connection reads every bulk track, so each has exactly one subscriber. A byte stream
    # never skips ahead, so its budget outlasts the run: a lost group is one the relay failed.
    bench bulk-sub "$edge" "$SECONDS_RUN" --name bulk --connections 1 --broadcasts 0 --subscribe "$BULK" \
        --fps 0 --startup 3s --max-delay "${SECONDS_RUN}s"
    pids+=("$HARNESS_PID")
    bench live-edge "$edge" "$SECONDS_RUN" --name live --connections "$LIVE_EDGE" --broadcasts 0 --subscribe 1 \
        --fps 0 --startup 3s --max-delay "$budget"
    pids+=("$HARNESS_PID")

    harness_spawn sampler "$DIR/sampler.log" python3 "$MIXED_DIR/analyze.py" sample --out "$DIR/metrics.jsonl" \
        --seconds "$SECONDS_RUN" \
        "origin=http://127.0.0.1:$origin_internal/metrics" "edge=http://127.0.0.1:$edge_internal/metrics"
    pids+=("$HARNESS_PID")

    # Late joiners arrive once the pool has settled, spread over the rest of the run so each
    # lands somewhere different in a two-second group.
    sleep "$WARMUP"
    local remaining=$((SECONDS_RUN - WARMUP))
    bench joiners "$edge" "$remaining" --name live --connections "$JOINERS" --broadcasts 0 --subscribe 1 \
        --fps 0 --startup "$((remaining / 3))s" --max-delay "$budget"
    pids+=("$HARNESS_PID")

    local status=0
    for pid in "${pids[@]}"; do
        harness_wait "$pid" || status=$?
    done
    harness_reap "$edge_pid"
    harness_reap "$origin_pid"
    return "$status"
}

status=0
for name in $SCENARIOS; do
    capacity="$AMPLE"
    [[ "$name" == tight ]] && capacity="$TIGHT"
    scenario "$name" "$capacity" || status=$?
done

python3 "$MIXED_DIR/analyze.py" report "$HARNESS_RUN" --warmup "$WARMUP" --out "$HARNESS_RUN/report.json" ||
    status=$?
exit $status
