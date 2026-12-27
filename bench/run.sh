#!/usr/bin/env bash
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../sh/jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../sh/jq.sh"

# Runs the local relay workloads: video over QUIC, and chat and fanout over each of
# BENCH_TRANSPORTS. With a base commit, the relay summary prints the base/current delta.
# BENCH_WORKLOAD=churn selects the publisher/viewer matrix on each requested transport.
# The Cargo bench targets are swole's to time (see bench/rust/README.md).
# `--runtime` instead compares one multi-threaded Tokio
# runtime with the same number of independent Tokio/epoll and io_uring workers
# on the current tree. The current load generator drives every relay so the
# workloads stay identical. `--audio` isolates the audio grouping/load-shape matrix.
# `--profile` captures relay profiles: std mutex waits by stack (lock), CPU stacks
# (cpu), or jemalloc heap snapshots and allocation churn (heap).
# `--shard` sweeps the QUIC shard count against the connection count.
# `--fanout` counts the chat fan-out's instructions per delivered group on one thread,
# for each BENCH_BASE revision and the current tree, independent of host load.

MODE=${1:-}
ROUNDS=${BENCH_RUNTIME_ROUNDS:-3}
if [[ ! $ROUNDS =~ ^[0-9]+$ ]] || ((10#$ROUNDS < 1)); then
    printf 'BENCH_RUNTIME_ROUNDS must be a positive integer, got %q\n' "$ROUNDS" >&2
    exit 1
fi
ROUNDS=$((10#$ROUNDS))

# One case measures far apart on performance and efficiency cores, so on a
# hybrid CPU pin this shell, and with it every build and benchmark process, to
# the performance cores it may already use. The kernel only lists them on Intel
# hybrid parts.
PINNED=
# Builds don't affect what a benchmark measures, so instructions mode compiles on
# every CPU this shell may use before it pins itself. Linux only, like that mode.
ALLOWED_CPUS=
if [[ $(uname -s) == Linux ]]; then
    ALLOWED_CPUS=$(python3 -c 'import os; print(",".join(map(str, sorted(os.sched_getaffinity(0)))))')
fi
if [[ -r /sys/devices/cpu_core/cpus ]]; then
    PINNED=$(
        python3 - "$$" <<'EOF'
import os, sys
pid = int(sys.argv[1])
cores = set()
for part in open("/sys/devices/cpu_core/cpus").read().strip().split(","):
    first, _, last = part.partition("-")
    cores.update(range(int(first), int(last or first) + 1))
allowed = cores & os.sched_getaffinity(pid)
if not allowed:
    sys.exit("cannot pin to the performance cores: none are in the allowed CPU set")
os.sched_setaffinity(pid, allowed)
print(",".join(map(str, sorted(allowed))))
EOF
    )
fi

# nproc counts the allowed CPUs, unless OpenMP variables override it.
usable_cpus() {
    env -u OMP_NUM_THREADS -u OMP_THREAD_LIMIT nproc
}
case $MODE in
    --audio)
        BASE=
        ;;
    --profile)
        # Instructions mode accepts several space-separated bases, rotated with current in each round.
        BASES=()
        for value in ${BENCH_BASE:-}; do
            BASES+=("$(git rev-parse --verify "$value^{commit}")")
        done
        BASE=${BASES[*]}
        # A client revision held fixed across bisect runs, so a newer client's behavior
        # doesn't move the historical relays it drives.
        GENERATOR=
        if [[ -n ${BENCH_GENERATOR:-} ]]; then
            GENERATOR=$(git rev-parse --verify "$BENCH_GENERATOR^{commit}")
        fi
        PROFILE_RUNTIME=${BENCH_PROFILE_RUNTIME:-tokio-workers}
        if [[ ! $PROFILE_RUNTIME =~ ^(tokio-workers|io-uring-workers)$ ]]; then
            printf 'profile runtime must be tokio-workers or io-uring-workers, got %q\n' "$PROFILE_RUNTIME" >&2
            exit 1
        fi
        PROFILE_MODES=${BENCH_PROFILE_MODES:-}
        PROFILE_WORKLOAD=${BENCH_PROFILE_WORKLOAD:-fanout}
        PROFILE_TRANSPORT=${BENCH_PROFILE_TRANSPORT:-quic}
        if [[ ! $PROFILE_TRANSPORT =~ ^(quic|ws|wss|tcp|tls)$ ]]; then
            printf 'profile transport must be quic, ws, wss, tcp, or tls, got %q\n' "$PROFILE_TRANSPORT" >&2
            exit 1
        fi
        PROFILE_WORKERS=${BENCH_PROFILE_WORKERS:-1 4 16}
        if [[ -z $PROFILE_MODES ]]; then
            printf 'BENCH_PROFILE_MODES must name one or more of: lock cpu heap instructions\n' >&2
            exit 1
        fi
        for value in $PROFILE_MODES; do
            if [[ ! $value =~ ^(lock|cpu|heap|instructions)$ ]]; then
                printf 'unknown profile mode %q; expected lock, cpu, heap, or instructions\n' "$value" >&2
                exit 1
            fi
        done
        # Instruction counts pair revisions in rotated rounds, so they run on their own.
        if [[ " $PROFILE_MODES " == *' instructions '* && $PROFILE_MODES != instructions ]]; then
            printf 'BENCH_PROFILE_MODES=instructions runs alone, not with %q\n' "$PROFILE_MODES" >&2
            exit 1
        fi
        if [[ $PROFILE_WORKLOAD == idle && $PROFILE_MODES != heap ]]; then
            printf 'the idle workload has no traffic to profile; it runs with BENCH_PROFILE_MODES=heap, got %q\n' "$PROFILE_MODES" >&2
            exit 1
        fi
        if { ((${#BASES[@]} > 1)) || [[ -n $GENERATOR ]]; } && [[ $PROFILE_MODES != instructions ]]; then
            printf 'only BENCH_PROFILE_MODES=instructions accepts several BENCH_BASE revisions or BENCH_GENERATOR\n' >&2
            exit 1
        fi
        for value in $PROFILE_WORKERS; do
            if [[ ! $value =~ ^[1-9][0-9]{0,2}$ ]] || ((value > 256)); then
                printf 'profile workers must be integers from 1 to 256, got %q\n' "$value" >&2
                exit 1
            fi
        done
        # Refuse at setup, after validating the selection but before creating evidence.
        if [[ $(uname -s) != Linux ]]; then
            printf 'relay profiling needs Linux for perf and /proc\n' >&2
            exit 1
        fi
        # Without frame pointers, perf's DWARF unwinder stops at the first relay frame,
        # and CPU stacks unwind by frame pointer alone.
        export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C force-frame-pointers=yes"
        ;;
    --fanout)
        # Several bases, each counted beside the current tree; see bench/fanout.py.
        BASES=()
        for value in ${BENCH_BASE:-}; do
            BASES+=("$(git rev-parse --verify "$value^{commit}")")
        done
        BASE=${BASES[*]}
        FANOUT_SCENARIOS=${BENCH_FANOUT_SCENARIOS:-model session}
        FANOUT_SUBSCRIBERS=${BENCH_FANOUT_SUBSCRIBERS:-1 64 512}
        for value in $FANOUT_SCENARIOS; do
            if [[ ! $value =~ ^(model|session|group)$ ]]; then
                printf 'unknown fan-out scenario %q; expected model, session, or group\n' "$value" >&2
                exit 1
            fi
        done
        for value in $FANOUT_SUBSCRIBERS; do
            if [[ ! $value =~ ^[1-9][0-9]{0,4}$ ]]; then
                printf 'fan-out subscribers must be integers from 1 to 99999, got %q\n' "$value" >&2
                exit 1
            fi
        done
        if [[ -n ${BENCH_FANOUT_CALLGRIND:-} ]] && ! command -v valgrind >/dev/null; then
            printf 'BENCH_FANOUT_CALLGRIND needs valgrind on PATH\n' >&2
            exit 1
        fi
        ;;
    --shard)
        BASE=
        SHARD_COUNTS=${BENCH_SHARD_COUNTS:-0 1 4 16}
        SHARD_CONNECTIONS=${BENCH_SHARD_CONNECTIONS:-16 64 256}
        for value in $SHARD_COUNTS $SHARD_CONNECTIONS; do
            if [[ ! $value =~ ^[0-9]+$ ]]; then
                printf 'shard benchmark counts must be integers, got %q\n' "$value" >&2
                exit 1
            fi
        done
        ;;
    --runtime)
        BASE=
        RUNTIME_WORKERS=${BENCH_RUNTIME_WORKERS:-}
        if [[ -z $RUNTIME_WORKERS ]]; then
            RUNTIME_WORKERS=$(usable_cpus)
            if ((RUNTIME_WORKERS > 256)); then
                RUNTIME_WORKERS=256
            fi
        fi
        if [[ ! $RUNTIME_WORKERS =~ ^[0-9]+$ ]] || ((10#$RUNTIME_WORKERS < 1 || 10#$RUNTIME_WORKERS > 256)); then
            printf 'runtime benchmark workers must be an integer from 1 to 256, got %q\n' "$RUNTIME_WORKERS" >&2
            exit 1
        fi
        RUNTIME_WORKERS=$((10#$RUNTIME_WORKERS))
        # Separate CPU sets keep the generator from stealing the relay's cores.
        if [[ -n ${BENCH_RELAY_CPUS:-}${BENCH_GENERATOR_CPUS:-} ]]; then
            python3 "$(dirname "${BASH_SOURCE[0]}")/instructions.py" affinity "$RUNTIME_WORKERS"
            PIN_CPUS=true
        fi
        ;;
    *)
        if (($# > 1)); then
            printf 'usage: run.sh [BASE]\n' >&2
            exit 2
        fi
        BASE=$MODE
        # Video stays on QUIC; chat (per-message cost) and fanout (per-byte cost) sweep the transports.
        case ${BENCH_WORKLOAD:-default} in
            default) RELAY_CASES=(quic/video) ;;
            churn) RELAY_CASES=() ;;
            *)
                printf 'expected default or churn\n' >&2
                exit 1
                ;;
        esac
        for value in ${BENCH_TRANSPORTS:-quic ws wss tcp tls}; do
            if [[ ! $value =~ ^(quic|ws|wss|tcp|tls)$ ]]; then
                printf 'unknown transport %q; expected quic, ws, wss, tcp, or tls\n' "$value" >&2
                exit 1
            fi
            if [[ ${BENCH_WORKLOAD:-default} == churn ]]; then
                for publishers in 8 32; do
                    for subscribers in 32 128; do
                        RELAY_CASES+=("$value/churn-$publishers-$subscribers")
                    done
                done
            else
                RELAY_CASES+=("$value/chat" "$value/fanout")
            fi
        done
        ;;
esac
ROOT=$(git rev-parse --show-toplevel)
# shellcheck source=bench/lock.sh
source "$ROOT/bench/lock.sh"
bench_lock "$0" "$@"
TARGET=${CARGO_TARGET_DIR:-$ROOT/target/bench}
if [[ $TARGET != /* ]]; then
    TARGET=$ROOT/$TARGET
fi
# A build cache may evict the directory a `target` symlink points to: recreate it rather
# than fail every build through a dangling link.
mkdir -p "$(readlink -m "$TARGET")"
BASE_TARGET=$TARGET/base
CURRENT_TARGET=$TARGET/current

ARTIFACTS=${BENCH_ARTIFACTS:-$ROOT/.tmp/bench}
mkdir -p "$ARTIFACTS"
ARTIFACTS=$(cd "$ARTIFACTS" && pwd -P)
# Each run copies bench/ and untracked sources, so it must land in neither.
if [[ $ARTIFACTS/ == "$ROOT"/bench/* ]] ||
    { [[ $ARTIFACTS/ == "$ROOT"/* ]] && ! git -C "$ROOT" check-ignore -q "$ARTIFACTS"; }; then
    printf 'BENCH_ARTIFACTS must be outside the repository, or git-ignored and outside bench/: %s\n' \
        "$ARTIFACTS" >&2
    exit 1
fi
RUN=$(mktemp -d "$ARTIFACTS/run.XXXXXX")
printf 'Benchmark evidence: %s\n' "$RUN"
WORKTREE=
WORKTREES=()
BUILD_PIDS=()
RELAY_PID=
HOST_PID=
LOAD_PID=
PROFILE_PID=
STDOUT_PID=
STDERR_PID=

cleanup() {
    if [[ -n $PROFILE_PID ]]; then
        # setsid made the profiler a group leader without forking, so its PID is the group.
        kill -- -"$PROFILE_PID" 2>/dev/null || true
        wait "$PROFILE_PID" 2>/dev/null || true
    fi
    if [[ -n $LOAD_PID ]]; then
        kill "$LOAD_PID" 2>/dev/null || true
        wait "$LOAD_PID" 2>/dev/null || true
    fi
    if [[ -n $HOST_PID ]]; then
        kill "$HOST_PID" 2>/dev/null || true
        wait "$HOST_PID" 2>/dev/null || true
    fi
    if [[ -n $RELAY_PID ]]; then
        "$BENCH_XTASK" harness stop "$RELAY_PID" 2>/dev/null || true
        wait "$RELAY_PID" 2>/dev/null || true
    fi
    # Builds read the worktrees below, so stop them first. Each leads its own group.
    local build worktree
    for build in ${BUILD_PIDS[@]+"${BUILD_PIDS[@]}"}; do
        kill -- -"$build" 2>/dev/null || true
        wait "$build" 2>/dev/null || true
    done
    for worktree in ${WORKTREE:+"$WORKTREE"} ${WORKTREES[@]+"${WORKTREES[@]}"}; do
        git -C "$ROOT" worktree remove --force "$worktree" >/dev/null 2>&1 || true
        rmdir "$worktree" 2>/dev/null || true
    done
    # Close both pipe writers before waiting for the owned log copiers.
    if [[ -n $STDOUT_PID ]]; then
        exec 1>&3 2>&4
        wait "$STDOUT_PID" || true
        wait "$STDERR_PID" || true
        exec 3>&- 4>&-
    fi
    printf 'Benchmark evidence retained: %s\n' "$RUN"
    if [[ -n $PINNED ]]; then
        printf 'Pinned to performance cores: %s\n' "$PINNED"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
exec 3>&1 4>&2
exec > >(tee "$RUN/stdout.log")
STDOUT_PID=$!
exec 2> >(tee "$RUN/stderr.log" >&4)
STDERR_PID=$!

python3 "$ROOT/bench/metadata.py" "$RUN" "$BASE" "$MODE" "${RUNTIME_WORKERS:-}" "$ROUNDS"
# Record external load before this session's builds and measurements add their own.
if [[ -r /proc/loadavg ]]; then cat /proc/loadavg >"$RUN/loadavg-start.txt"; fi
cp -R "$ROOT/bench/workloads" "$RUN/workloads"
cp -R "$ROOT/bench" "$RUN/harness"

checkout_base() {
    # Cargo merges every ancestor's .cargo/config.toml. A nested worktree would
    # inherit this checkout's settings instead of measuring the base in isolation.
    WORKTREE=$(mktemp -d "${TMPDIR:-/tmp}/moq-bench-base.XXXXXX")
    git worktree add --detach "$WORKTREE" "$1" >/dev/null
}

# shellcheck source=bench/relay.sh
source "$ROOT/bench/relay.sh"

print_current_relay() {
    printf '\n%-18s %11s %11s %10s %10s %9s %9s %10s %11s %11s %10s\n' \
        case send-Mbps recv-Mbps send-fps recv-fps loss-% p99-ms CPU-cores CPU-us/frame cores/Gbps RSS-MiB
    for case in "${RELAY_CASES[@]}"; do
        # Host CPU and RSS exist only where the sampler ran (Linux).
        jq --binary -r --arg case "$case" 'def fixed: if . == null then "n/a" else (. * 1000 | round / 1000 | tostring) end; [
			$case,
			(.send_mbps | tostring),
			(.recv_mbps | tostring),
			(.send_fps | tostring),
			(.recv_fps | tostring),
			(.loss_pct | tostring),
			(.latency_p99_ms // "n/a" | tostring),
			(.cpu_cores | fixed),
			(.cpu_us_per_frame | fixed),
			(.cpu_cores_per_gbps | fixed),
			(.rss_bytes | if . then . / 1048576 else null end | fixed)
		] | @tsv' "$RUN/relay/current/$case/summary.json" |
            while IFS=$'\t' read -r name send recv send_fps recv_fps loss p99 cpu per_frame per_gbps rss; do
                printf '%-18s %11.3f %11.3f %10.1f %10.1f %9.3f %9s %10s %11s %11s %10s\n' \
                    "$name" "$send" "$recv" "$send_fps" "$recv_fps" "$loss" "$p99" "$cpu" "$per_frame" "$per_gbps" "$rss"
            done
    done
}

aggregate_runtime() {
    local runtime=$1
    local workload=$2
    local output=$RUN/relay/$runtime/$workload.json
    local -a samples=("$RUN"/relay/"$runtime"/round-*/"$workload"/summary.json)

    jq --binary -s --arg runtime "$runtime" --arg workload "$workload" '
		def median:
			sort as $values
			| ($values | length) as $count
			| if $count % 2 == 1 then $values[($count / 2 | floor)]
			  else (($values[$count / 2 - 1] + $values[$count / 2]) / 2)
			  end;
		{
			runtime: $runtime,
			workload: $workload,
			samples: length,
			recv_mbps: (map(.recv_mbps) | median),
			latency_p99_ms: (map(.latency_p99_ms) | median),
			loss_pct: (map(.loss_pct) | median),
			cpu_user_cores: (map(.cpu_user_cores) | median),
			cpu_system_cores: (map(.cpu_system_cores) | median),
			cpu_cores: (map(.cpu_cores) | median),
			ctx_voluntary_s: (map(.ctx_voluntary_s) | median),
			ctx_involuntary_s: (map(.ctx_involuntary_s) | median),
			rss_bytes: (map(.rss_bytes) | median),
			threads: (map(.threads) | median)
		}
	' "${samples[@]}" >"$output"
}

print_runtime_comparison() {
    local workload runtime

    for workload in video fanout video-heavy fanout-heavy; do
        for runtime in tokio-shared tokio-workers io-uring-workers; do
            aggregate_runtime "$runtime" "$workload"
        done
    done

    printf '\nRuntime comparison (%d workers, median of %d rounds)\n' "$RUNTIME_WORKERS" "$ROUNDS"
    printf 'tokio-shared uses %d workers plus one QUIC I/O thread. Worker modes use %d data threads plus one control thread.\n' \
        "$RUNTIME_WORKERS" "$RUNTIME_WORKERS"
    printf '%-13s %-16s %10s %8s %7s %8s %8s %9s %9s %9s %9s %7s\n' \
        workload runtime recv-Mbps p99-ms loss-% CPU user-CPU sys-CPU vol-ctx/s invol/s RSS-MiB threads
    for workload in video fanout video-heavy fanout-heavy; do
        for runtime in tokio-shared tokio-workers io-uring-workers; do
            jq --binary -r '[
				.workload,
				.runtime,
				.recv_mbps,
				.latency_p99_ms,
				.loss_pct,
				.cpu_cores,
				.cpu_user_cores,
				.cpu_system_cores,
				.ctx_voluntary_s,
				.ctx_involuntary_s,
				(.rss_bytes / 1048576),
				.threads
			] | @tsv' "$RUN/relay/$runtime/$workload.json" |
                while IFS=$'\t' read -r name mode recv p99 loss cpu user system voluntary involuntary rss threads; do
                    printf '%-13s %-16s %10.3f %8.1f %7.3f %8.3f %8.3f %9.3f %9.1f %9.1f %9.1f %7.1f\n' \
                        "$name" "$mode" "$recv" "$p99" "$loss" "$cpu" "$user" "$system" \
                        "$voluntary" "$involuntary" "$rss" "$threads"
                done
        done
    done

    printf '\nMedian deltas (negative CPU means the second mode used less)\n'
    printf '%-13s %-29s %12s %12s %12s\n' workload comparison CPU p99-ms sys-CPU
    for workload in video fanout video-heavy fanout-heavy; do
        jq --binary -r -s '
			def change($before; $after):
				if $before == 0 then "n/a" else
					((($after / $before - 1) * 10000 | round) / 100 | tostring) + "%"
				end;
			def comparison($before; $after):
				[
					$after.workload,
					($before.runtime + " -> " + $after.runtime),
					change($before.cpu_cores; $after.cpu_cores),
					change($before.latency_p99_ms; $after.latency_p99_ms),
					change($before.cpu_system_cores; $after.cpu_system_cores)
				] | @tsv;
			comparison(.[0]; .[1]), comparison(.[2]; .[3])
		' "$RUN/relay/tokio-shared/$workload.json" "$RUN/relay/tokio-workers/$workload.json" \
            "$RUN/relay/tokio-workers/$workload.json" "$RUN/relay/io-uring-workers/$workload.json" |
            while IFS=$'\t' read -r name comparison cpu p99 system; do
                printf '%-13s %-29s %12s %12s %12s\n' "$name" "$comparison" "$cpu" "$p99" "$system"
            done
    done
}

run_audio_comparison() {
    generate_certificate
    printf 'Building relay and audio load generator...\n'
    CARGO_TARGET_DIR=$CURRENT_TARGET cargo build --locked --release -p moq-relay -p moq-bench
    LOAD_BIN=$CURRENT_TARGET/release/moq-bench
    HOST_CMD=("$LOAD_BIN" host)

    printf '\nAudio grouping: 50 / 400 fps, 200-byte frames, per-packet / 20 / 100 / 200 ms groups\n'
    printf 'shape\trecv-fps\tp99-ms\tCPU\tRSS-MiB\n'
    local connections subscribers group_size label shape fps
    for shape in 50:0 50:4 50:9 400:0 400:7; do
        fps=${shape%:*}
        group_size=${shape#*:}
        for connections in 16 32; do
            for subscribers in 2 8; do
                label=room-$fps-$connections-$subscribers-$group_size
                run_workload "$label" "$CURRENT_TARGET/release/moq-relay" audio '' 1 \
                    --connections "$connections" --subscribe "$subscribers" --fps "$fps" --group-size "$group_size"
                print_audio_sample "$label" audio
            done
        done
        for connections in 65 201; do
            label=fanout-$fps-$connections-$group_size
            run_workload "$label" "$CURRENT_TARGET/release/moq-relay" audio-fanout '' 1 \
                --connections "$connections" --fps "$fps" --group-size "$group_size"
            print_audio_sample "$label" audio-fanout
        done
    done
}

print_audio_sample() {
    local label=$1
    local workload=$2
    jq --binary -r --arg shape "$label" '[
        $shape, .recv_fps, .latency_p99_ms, (.cpu_cores // "n/a"),
        (if .rss_bytes then .rss_bytes / 1048576 else "n/a" end)
    ] | @tsv' "$RUN/relay/$label/$workload/summary.json"
}

# Every relay reads its certificate from disk: worker runtimes and the wss listener need a file.
generate_certificate() {
    if ! command -v openssl >/dev/null; then
        printf 'relay workloads need openssl to generate a temporary certificate\n' >&2
        return 1
    fi

    umask 077
    if ! (cd "$RUN" && umask 077 && "$ROOT/sh/xtask" harness localhost) >"$RUN/openssl.log" 2>&1; then
        printf 'failed to generate the temporary benchmark certificate:\n' >&2
        cat "$RUN/openssl.log" >&2
        return 1
    fi
}

# The runtime matrix and profiling use identical feature selection and support checks.
build_workers() {
    local checkout=$1 target=$2 profile=$3
    local -a features=()
    # A revision from before the relay always compiled io_uring on Linux names it as a feature.
    if grep -q '^io-uring = ' "$checkout/rs/moq-relay/Cargo.toml"; then
        features+=(moq-relay/io-uring)
    fi
    if [[ ${4:-} == heap ]]; then
        # moq-relay/jemalloc selects the relay's self dev-dependency, which this build omits.
        features+=(jemalloc)
    fi
    printf 'Building worker runtimes: %s (%s)\n' "$checkout" "$profile"
    (
        # Read just this revision's configuration, even in a nested scratch worktree.
        cd /
        CARGO_TARGET_DIR=$target cargo --config "$checkout/.cargo/config.toml" build \
            --manifest-path "$checkout/Cargo.toml" --locked --profile "$profile" \
            -p moq-relay -p moq-bench --features "${features[*]}"
    )
}

# Support is the host's, not a revision's, so the current tree's probe answers for
# every revision. Takes the current tree's target directory and Cargo profile.
check_uring() {
    printf 'Checking io_uring support...\n'
    (
        # Read just this tree's configuration, as build_workers does, so the probe
        # lands where its workers do.
        cd /
        CARGO_TARGET_DIR=$1 cargo --config "$ROOT/.cargo/config.toml" build --manifest-path "$ROOT/Cargo.toml" \
            --locked --quiet --profile "$2" -p moq-uring --no-default-features --features _probe
    )
    if ! "$1/$2/moq-uring-probe"; then
        printf 'worker benchmarks need Linux 6.12+ with io_uring permitted by the host\n' >&2
        return 1
    fi
}

run_runtime_comparison() {
    if [[ $(uname -s) != Linux ]]; then
        printf 'runtime comparison needs Linux for io_uring and /proc metrics\n' >&2
        return 1
    fi
    generate_certificate

    build_workers "$ROOT" "$CURRENT_TARGET" release
    LOAD_BIN=$CURRENT_TARGET/release/moq-bench
    HOST_CMD=("$LOAD_BIN" host)
    check_uring "$CURRENT_TARGET" release

    local -a runtimes=(tokio-shared tokio-workers io-uring-workers)
    local round workload offset index runtime
    for workload in video fanout video-heavy fanout-heavy; do
        printf '\nRelay runtime workload: %s\n' "$workload"
        for ((round = 1; round <= ROUNDS; round++)); do
            # Rotate the order so thermal drift and other time-dependent noise do
            # not consistently favor the same runtime.
            offset=$(((round - 1) % ${#runtimes[@]}))
            for ((index = 0; index < ${#runtimes[@]}; index++)); do
                runtime=${runtimes[$(((index + offset) % ${#runtimes[@]}))]}
                printf '  round %d/%d: %s\n' "$round" "$ROUNDS" "$runtime"
                run_workload "$runtime/round-$round" "$CURRENT_TARGET/release/moq-relay" \
                    "$workload" "$runtime" "$RUNTIME_WORKERS"
            done
        done
    done

    print_runtime_comparison
}

# Each workload's load axis is its connection count: every room connection
# publishes and subscribes, while fanout adds subscribers to one publisher. A
# cost that grows with the shard count or the load shows up as a slope across
# the shard counts or the connection counts, which one default-versus-single-
# socket run cannot show.
run_shard_sweep() {
    if [[ $(uname -s) != Linux ]]; then
        printf 'shard sweep needs Linux: only it steers a reuseport group\n' >&2
        return 1
    fi
    generate_certificate

    printf 'Building relay and load generator...\n'
    CARGO_TARGET_DIR=$CURRENT_TARGET cargo build --locked --release -p moq-relay -p moq-bench
    LOAD_BIN=$CURRENT_TARGET/release/moq-bench
    HOST_CMD=("$LOAD_BIN" host)

    local cpus workload connections shards label
    cpus=$(usable_cpus)
    for workload in video fanout; do
        for connections in $SHARD_CONNECTIONS; do
            for shards in $SHARD_COUNTS; do
                label=shard-$shards-$connections
                printf '  %s: %d connections, %d shards\n' "$workload" "$connections" "$shards"
                # Zero shards is the shared runtime, given every CPU.
                if ((shards == 0)); then
                    run_workload "$label" "$CURRENT_TARGET/release/moq-relay" "$workload" tokio-shared "$cpus" \
                        --connections "$connections"
                else
                    run_workload "$label" "$CURRENT_TARGET/release/moq-relay" "$workload" tokio-workers "$shards" \
                        --connections "$connections"
                fi
            done
        done
    done

    printf '\nShard sweep (0 shards uses %d shared workers plus one QUIC I/O thread)\n' "$cpus"
    # sock-drops: datagrams the kernel dropped at the relay's own UDP sockets
    # (full receive queues), and gen-drops at the load generator's; see the README.
    printf '%-8s %11s %7s %10s %10s %8s %7s %8s %9s %9s %10s %9s\n' \
        workload connections shards recv-Mbps recv-fps p99-ms loss-% CPU CPU/conn RSS-MiB sock-drops gen-drops
    for workload in video fanout; do
        for connections in $SHARD_CONNECTIONS; do
            for shards in $SHARD_COUNTS; do
                jq --binary -r --arg connections "$connections" --arg shards "$shards" '[
                    .workload, $connections, $shards, .recv_mbps, .recv_fps, .latency_p99_ms, .loss_pct,
                    .cpu_cores, (.cpu_cores / ($connections | tonumber)), (.rss_bytes / 1048576),
                    (.udp_drops // "n/a"), (.generator.udp_drops // "n/a")
                ] | @tsv' "$RUN/relay/shard-$shards-$connections/$workload/summary.json" |
                    while IFS=$'\t' read -r name conns count recv fps p99 loss cpu per rss drops gen_drops; do
                        printf '%-8s %11s %7s %10.3f %10.1f %8.1f %7.3f %8.3f %9.5f %9.1f %10s %9s\n' \
                            "$name" "$conns" "$count" "$recv" "$fps" "$p99" "$loss" "$cpu" "$per" "$rss" "$drops" "$gen_drops"
                    done
            done
        done
    done
}

run_profiles() {
    # Refuse before the build when the host would refuse a capture.
    local mode
    for mode in $PROFILE_MODES; do
        python3 "$ROOT/bench/profile.py" check "$mode"
        if [[ $mode == instructions ]]; then
            python3 "$ROOT/bench/instructions.py" check "$PROFILE_WORKERS"
        fi
    done
    generate_certificate

    if [[ $PROFILE_MODES == instructions ]]; then
        run_instructions
        return
    fi

    if [[ -n $BASE ]]; then
        checkout_base "$BASE"
        mkdir -p "$RUN/base-context"
        (cd "$WORKTREE" && python3 "$ROOT/bench/metadata.py" "$RUN/base-context" "$BASE" --profile)
    fi
    local label checkout target
    local -a revisions=(current)
    if [[ -n $BASE ]]; then revisions=(base current); fi
    if [[ $PROFILE_RUNTIME == io-uring-workers ]]; then
        check_uring "$CURRENT_TARGET/profile" profiling
    fi
    for mode in $PROFILE_MODES; do
        # The current generator and sampler drive both revisions, including old bases
        # whose own harness cannot select the io_uring runtime.
        build_workers "$ROOT" "$CURRENT_TARGET/profile" profiling "$mode"
        LOAD_BIN=$CURRENT_TARGET/profile/profiling/moq-bench
        HOST_CMD=("$LOAD_BIN" host)
        for label in "${revisions[@]}"; do
            checkout=$ROOT target=$CURRENT_TARGET/profile
            if [[ $label == base ]]; then
                checkout=$WORKTREE target=$BASE_TARGET/profile
                build_workers "$checkout" "$target" profiling "$mode"
            fi
            run_profile "$mode" "$label" "$target/profiling/moq-relay"
        done
    done
}

# Run each QUEUED_BUILDS shell command with its output in the matching QUEUED_LOGS file, on
# every allowed CPU and BENCH_BUILD_JOBS at a time: fat LTO links on one thread, but each
# link takes gigabytes. Each runs as its own process group, so cleanup stops its rustc too.
# Sets BUILD_STATUS to each command's exit status.
run_queued_builds() {
    local jobs=${BENCH_BUILD_JOBS:-4} first index launched
    BUILD_STATUS=()
    for ((first = 0; first < ${#QUEUED_BUILDS[@]}; first += jobs)); do
        BUILD_PIDS=()
        for ((index = first; index < first + jobs && index < ${#QUEUED_BUILDS[@]}; index++)); do
            # setsid makes each build a group leader without forking.
            setsid taskset -c "$ALLOWED_CPUS" bash -c "${QUEUED_BUILDS[$index]}" >"${QUEUED_LOGS[$index]}" 2>&1 &
            BUILD_PIDS+=($!)
        done
        launched=${#BUILD_PIDS[@]}
        for ((index = 0; index < launched; index++)); do
            BUILD_STATUS[first + index]=0
            wait "${BUILD_PIDS[$index]}" || BUILD_STATUS[first + index]=$?
            # Reaped, so cleanup must not signal a group that ID may now name.
            unset "BUILD_PIDS[$index]"
        done
    done
}

# Check out one revision in the checkout's ignored scratch space, where it loads
# only its own Cargo configuration. Both the checkout and its target persist,
# keyed by revision: a fresh checkout's new mtimes would rebuild every workspace
# crate on a host without a compiler cache.
revision_checkout() {
    local sha=$1 label=$2 worktree=$ROOT/.tmp/bench-revisions/$1
    if [[ ! -f $worktree/.git || $(git -C "$worktree" rev-parse HEAD 2>/dev/null) != "$sha" ]] ||
        [[ -n $(git -C "$worktree" status --porcelain 2>/dev/null) ]]; then
        git worktree remove --force "$worktree" >/dev/null 2>&1 || rm -rf "$worktree"
        git worktree prune
        mkdir -p "$ROOT/.tmp/bench-revisions"
        git worktree add --detach "$worktree" "$sha" >/dev/null
    fi
    mkdir -p "$RUN/base-context/$label"
    (cd "$worktree" && python3 "$ROOT/bench/metadata.py" "$RUN/base-context/$label" "$sha" --profile)
    REVISION_CHECKOUT=$worktree
}

# Count every base and the current tree in rotated order, so each round measures
# all revisions back to back and no revision always runs first. One generator and
# sampler drive every relay, including old bases whose own harness cannot select
# the io_uring runtime: BENCH_GENERATOR's, or else the current tree's.
run_instructions() {
    local label sha round index next generator
    # Measured revisions, then what gets built: those plus a generator measured nowhere.
    local -a labels=() targets=() checkouts=()
    for sha in ${BASES[@]+"${BASES[@]}"}; do
        label=base
        if ((${#BASES[@]} > 1)); then label=base-${sha:0:12}; fi
        revision_checkout "$sha" "$label"
        labels+=("$label")
        checkouts+=("$REVISION_CHECKOUT")
        targets+=("$TARGET/revisions/$sha/profile")
    done
    labels+=(current)
    checkouts+=("$ROOT")
    # The working tree changes under one target; Cargo's fingerprints track it.
    targets+=("$TARGET/revisions/current/profile")
    local -a build_labels=("${labels[@]}") build_checkouts=("${checkouts[@]}") build_targets=("${targets[@]}")
    generator=${targets[-1]}
    if [[ -n $GENERATOR ]]; then
        generator=$TARGET/revisions/$GENERATOR/profile
        if [[ " ${BASES[*]} " != *" $GENERATOR "* ]]; then
            revision_checkout "$GENERATOR" generator
            build_labels+=(generator)
            build_checkouts+=("$REVISION_CHECKOUT")
            build_targets+=("$generator")
        fi
    fi

    mkdir -p "$RUN/build"
    QUEUED_BUILDS=() QUEUED_LOGS=()
    for ((index = 0; index < ${#build_labels[@]}; index++)); do
        QUEUED_BUILDS+=("$(declare -f build_workers); build_workers $(printf '%q ' \
            "${build_checkouts[$index]}" "${build_targets[$index]}" profiling instructions)")
        QUEUED_LOGS+=("$RUN/build/${build_labels[$index]}.log")
    done
    run_queued_builds
    for ((index = 0; index < ${#build_labels[@]}; index++)); do
        if ((BUILD_STATUS[index] != 0)); then
            printf 'build failed for %s:\n' "${build_labels[$index]}" >&2
            tail -n 40 "$RUN/build/${build_labels[$index]}.log" >&2
            return 1
        fi
        tail -n 1 "$RUN/build/${build_labels[$index]}.log"
    done
    LOAD_BIN=$generator/profiling/moq-bench
    HOST_CMD=("$LOAD_BIN" host)
    # A generator pinned before the sampler became `moq-bench host` built it as its
    # own binary. Only a pinned generator's sha-keyed target is free of artifacts
    # left by an older working tree.
    if [[ -n $GENERATOR && -x $generator/profiling/moq-bench-host ]]; then
        HOST_CMD=("$generator/profiling/moq-bench-host")
    fi
    if [[ $PROFILE_RUNTIME == io-uring-workers ]]; then
        check_uring "${targets[-1]}" profiling
    fi
    for ((round = 1; round <= ROUNDS; round++)); do
        for ((index = 0; index < ${#labels[@]}; index++)); do
            next=$(((index + round - 1) % ${#labels[@]}))
            run_profile instructions "${labels[$next]}/round-$round" "${targets[$next]}/profiling/moq-relay"
        done
    done
    python3 "$ROOT/bench/instructions.py" summarize "$RUN" "${labels[@]}"
}

# Count the chat fan-out per delivered group on one thread, for every base and the current
# tree: each `bench/fanout/<scenario>` harness builds against that revision's own crates and
# lock, so a count is the code's alone, whatever else the host runs. A scenario whose API a
# revision predates is reported unsupported rather than failing the run.
run_fanout() {
    if [[ $(uname -s) != Linux ]] || ! command -v perf >/dev/null; then
        printf 'fan-out counts need Linux perf\n' >&2
        return 1
    fi
    local cpu=${BENCH_FANOUT_CPU:-${ALLOWED_CPUS##*,}}
    local label sha index scenario dir binary status
    local -a labels=() revisions=() checkouts=() keys=() build_dirs=() extra=()
    for sha in ${BASES[@]+"${BASES[@]}"}; do
        label=base
        if ((${#BASES[@]} > 1)); then label=base-${sha:0:12}; fi
        revision_checkout "$sha" "$label"
        labels+=("$label")
        revisions+=("$sha")
        checkouts+=("$REVISION_CHECKOUT")
        keys+=("$sha")
    done
    labels+=(current)
    revisions+=("$(git rev-parse HEAD)")
    checkouts+=("$ROOT")
    # The working tree changes under one target; Cargo's fingerprints track it.
    keys+=(current)

    # A build cache that evicts the `target` directory under a long sweep fails every later
    # build; BENCH_FANOUT_TARGET names a directory it doesn't manage.
    local harnesses=${BENCH_FANOUT_TARGET:-$TARGET/fanout} target
    QUEUED_BUILDS=() QUEUED_LOGS=()
    for ((index = 0; index < ${#labels[@]}; index++)); do
        for scenario in $FANOUT_SCENARIOS; do
            dir=$RUN/fanout/${labels[$index]}/$scenario
            mkdir -p "$dir"
            cp -R "$ROOT/bench/fanout/$scenario/." "$dir/"
            # This revision's crates and kio source, resolved by its own lock.
            python3 "$ROOT/bench/fanout.py" rewrite "$dir/Cargo.toml" "${checkouts[$index]}"
            cp "${checkouts[$index]}/Cargo.lock" "$dir/Cargo.lock"
            target=$harnesses/${keys[$index]}/$scenario
            # shellcheck disable=SC2016 # expanded by the build's own shell
            QUEUED_BUILDS+=("$(printf 'mkdir -p "$(readlink -m %q)" && cd %q && CARGO_TARGET_DIR=%q cargo build --release' \
                "$target" "$dir" "$target")")
            QUEUED_LOGS+=("$dir/build.log")
            build_dirs+=("$dir")
        done
    done
    run_queued_builds
    for ((index = 0; index < ${#build_dirs[@]}; index++)); do
        dir=${build_dirs[$index]}
        if ((BUILD_STATUS[index] == 0)); then
            continue
        fi
        if [[ $dir == "$RUN/fanout/current/"* ]]; then
            printf 'the current tree'"'"'s fan-out harness failed to build:\n' >&2
            tail -n 40 "$dir/build.log" >&2
            return 1
        fi
        printf 'fan-out harness %s does not build; reported unsupported\n' "${dir#"$RUN"/fanout/}"
        touch "$dir/unsupported"
    done

    if [[ -n ${BENCH_FANOUT_VERSION:-} ]]; then extra+=(--version "$BENCH_FANOUT_VERSION"); fi
    if [[ -n ${BENCH_FANOUT_CALLGRIND:-} ]]; then extra+=(--callgrind); fi
    printf 'Counting user instructions on CPU %s\n' "$cpu"
    for scenario in $FANOUT_SCENARIOS; do
        for ((index = 0; index < ${#labels[@]}; index++)); do
            dir=$RUN/fanout/${labels[$index]}/$scenario
            binary=$harnesses/${keys[$index]}/$scenario/release/fanout-$scenario
            if [[ -f $dir/unsupported ]]; then binary=-; fi
            # shellcheck disable=SC2086 # one argument per subscriber count
            python3 "$ROOT/bench/fanout.py" measure "$RUN" "${labels[$index]}" "${revisions[$index]}" \
                "$scenario" "$binary" "$cpu" $FANOUT_SUBSCRIBERS ${extra[@]+"${extra[@]}"}
        done
    done
    python3 "$ROOT/bench/fanout.py" summarize "$RUN"
}

# Each profiled run follows an unprofiled control on the same binary, so the
# throughput and CPU difference shows the profiler's overhead.
run_profile() {
    local mode=$1 label=$2 relay=$3
    local workers control profiled
    local PIN_CPUS=false
    if [[ $mode == instructions ]]; then PIN_CPUS=true; fi
    # An idle heap run reports each connection's memory, with no throughput to compare.
    local view=$mode
    if [[ $PROFILE_WORKLOAD == idle ]]; then view=idle; fi
    TRANSPORT=$PROFILE_TRANSPORT
    case $view in
        lock)
            printf '\nLock wait: %s over %s, %s, %s\n' "$PROFILE_WORKLOAD" "$TRANSPORT" "$PROFILE_RUNTIME" "$label"
            printf '%-8s %5s %8s %13s %13s %10s %10s %13s %9s\n' \
                workers idle switches control-fps profiled-fps control-CPU profiled-CPU mutex-wait-ms wait/CPU
            ;;
        cpu)
            printf '\nCPU stacks: %s over %s, %s, %s, sampled at 999 Hz\n' "$PROFILE_WORKLOAD" "$TRANSPORT" "$PROFILE_RUNTIME" "$label"
            printf '%-8s %13s %13s %10s %10s %9s %11s\n' \
                workers control-fps profiled-fps control-CPU profiled-CPU samples sampled-CPU
            ;;
        heap)
            printf '\nHeap: %s over %s, %s, %s, jemalloc retained MiB and churn over the steady window\n' "$PROFILE_WORKLOAD" "$TRANSPORT" "$PROFILE_RUNTIME" "$label"
            printf '%-8s %13s %13s %10s %10s %10s %10s %9s %9s %9s %11s %10s\n' \
                workers control-fps profiled-fps control-CPU profiled-CPU control-RSS profiled-RSS \
                before steady teardown churn-MiB/s allocs/s
            ;;
        idle)
            printf '\nIdle heap over %s, %s, %s: KiB per live connection, retained MiB and churn\n' "$TRANSPORT" "$PROFILE_RUNTIME" "$label"
            printf '%-8s %11s %13s %14s %10s %9s %9s %9s %11s\n' \
                workers connections control-RSS/c profiled-RSS/c heap/c before steady teardown churn-MiB/s
            ;;
        instructions)
            printf '\nInstructions: %s over %s, %s, %s\n' "$PROFILE_WORKLOAD" "$TRANSPORT" "$PROFILE_RUNTIME" "$label"
            ;;
    esac
    for workers in $PROFILE_WORKERS; do
        # Instruction counts compare revisions under the same profiler, so the paired
        # revisions are the control instead of an unprofiled run of each.
        if [[ $mode != instructions ]]; then
            run_workload "$label/control-$mode-$workers" "$relay" "$PROFILE_WORKLOAD" "$PROFILE_RUNTIME" "$workers"
        fi
        PROFILE=$mode
        run_workload "$label/$mode-$workers" "$relay" "$PROFILE_WORKLOAD" "$PROFILE_RUNTIME" "$workers"
        PROFILE=
        control=$RUN/relay/$label/control-$mode-$workers/$PROFILE_WORKLOAD/summary.json
        profiled=$RUN/relay/$label/$mode-$workers/$PROFILE_WORKLOAD
        case $view in
            idle)
                jq --binary -r -s '[
                    .[0].connections, (.[0].rss_bytes_per_connection / 1024), (.[1].rss_bytes_per_connection / 1024),
                    (.[2].heap_bytes_per_connection / 1024),
                    (.[2].retained_bytes | .before, .["steady-end"], .teardown | . / 1048576),
                    (.[2].churn_bytes_per_s / 1048576)
                ] | @tsv' "${control%/*}/idle.json" "$profiled/idle.json" "$profiled/heap/heap.json" |
                    while IFS=$'\t' read -r connections control_rss profiled_rss heap before steady teardown churn; do
                        printf '%-8s %11s %13.1f %14.1f %10.1f %9.1f %9.1f %9.1f %11.2f\n' "$workers" "$connections" \
                            "$control_rss" "$profiled_rss" "$heap" "$before" "$steady" "$teardown" "$churn"
                    done
                ;;
            instructions)
                jq --binary -r '"\(.instructions_per_frame / 1000 | round) kinstr/frame at \(.recv_fps | round) fps"' \
                    "$profiled/instructions/instructions.json"
                ;;
            lock)
                jq --binary -r -s '[
                    .[0].recv_fps, .[1].recv_fps, .[0].cpu_cores, .[1].cpu_cores,
                    # The QUIC workers only: a shared runtime thread may barely run.
                    ([.[2].idle[] | select(test("-[0-9]+$"))] | length),
                    ([.[2].workers[] | select(.comm | test("-[0-9]+$")).switches] | min // 0),
                    ([.[2].workers[].mutex_wait_ns] | add / 1000000),
                    ([.[2].workers[].mutex_wait_ns] | add) / ([.[2].workers[].cpu_ns] | add)
                ] | @tsv' "$control" "$profiled/summary.json" "$profiled/lock/lock.json" |
                    while IFS=$'\t' read -r control_fps profiled_fps control_cpu profiled_cpu idle switches wait share; do
                        printf '%-8s %5s %8s %13.1f %13.1f %10.3f %10.3f %13.1f %9.4f\n' "$workers" "$idle" "$switches" \
                            "$control_fps" "$profiled_fps" "$control_cpu" "$profiled_cpu" "$wait" "$share"
                    done
                jq --binary -r '.ambiguous | select(length > 0) | "  left out \(length) shared threads barely seen in the window"' \
                    "$profiled/lock/lock.json"
                ;;
            cpu)
                jq --binary -r -s '[
                    .[0].recv_fps, .[1].recv_fps, .[0].cpu_cores, .[1].cpu_cores, .[2].samples, .[2].sampled_cores
                ] | @tsv' "$control" "$profiled/summary.json" "$profiled/cpu/cpu.json" |
                    while IFS=$'\t' read -r control_fps profiled_fps control_cpu profiled_cpu samples sampled; do
                        printf '%-8s %13.1f %13.1f %10.3f %10.3f %9s %11.3f\n' "$workers" \
                            "$control_fps" "$profiled_fps" "$control_cpu" "$profiled_cpu" "$samples" "$sampled"
                    done
                ;;
            heap)
                jq --binary -r -s '[
                    .[0].recv_fps, .[1].recv_fps, .[0].cpu_cores, .[1].cpu_cores,
                    (.[0].rss_bytes / 1048576), (.[1].rss_bytes / 1048576),
                    (.[2].retained_bytes | .before, .["steady-end"], .teardown | . / 1048576),
                    (.[2].churn_bytes_per_s / 1048576), .[2].churn_allocs_per_s
                ] | @tsv' "$control" "$profiled/summary.json" "$profiled/heap/heap.json" |
                    while IFS=$'\t' read -r control_fps profiled_fps control_cpu profiled_cpu control_rss profiled_rss \
                        before steady teardown churn allocs; do
                        printf '%-8s %13.1f %13.1f %10.3f %10.3f %10.1f %10.1f %9.1f %9.1f %9.1f %11.1f %10.0f\n' \
                            "$workers" "$control_fps" "$profiled_fps" "$control_cpu" "$profiled_cpu" \
                            "$control_rss" "$profiled_rss" "$before" "$steady" "$teardown" "$churn" "$allocs"
                    done
                ;;
        esac
    done
    case $view in
        lock) printf '\nMutex stacks (flamegraph folded format): %s/relay/%s/lock-*/%s/lock/mutex.folded\n' "$RUN" "$label" "$PROFILE_WORKLOAD" ;;
        cpu) printf '\nCPU stacks (flamegraph folded format): %s/relay/%s/cpu-*/%s/cpu/cpu.folded\n' "$RUN" "$label" "$PROFILE_WORKLOAD" ;;
        idle) printf '\nHeap stacks (flamegraph folded format): %s/relay/%s/heap-*/idle/heap/{growth,churn,retained,teardown}.folded\n' \
            "$RUN" "$label" ;;
        heap) printf '\nHeap stacks (flamegraph folded format): %s/relay/%s/heap-*/%s/heap/{churn,retained,teardown}.folded\n' \
            "$RUN" "$label" "$PROFILE_WORKLOAD" ;;
    esac
}

cd "$ROOT"

if [[ $MODE == --audio ]]; then
    run_audio_comparison
    exit 0
elif [[ $MODE == --runtime ]]; then
    run_runtime_comparison
    exit 0
elif [[ $MODE == --profile ]]; then
    run_profiles
    exit 0
elif [[ $MODE == --shard ]]; then
    run_shard_sweep
    exit 0
elif [[ $MODE == --fanout ]]; then
    run_fanout
    exit 0
elif [[ -n $BASE ]]; then
    BASE_COMMIT=$(git rev-parse --verify "$BASE^{commit}")
    checkout_base "$BASE_COMMIT"
    mkdir -p "$RUN/base-context"
    (
        cd "$WORKTREE"
        python3 "$ROOT/bench/metadata.py" "$RUN/base-context" "$BASE_COMMIT" comparison-base
    )

    printf '\nBuilding relay binaries...\n'
    (
        cd "$WORKTREE"
        CARGO_TARGET_DIR=$BASE_TARGET cargo build --locked --release -p moq-relay
    )
    cp "$BASE_TARGET/release/moq-relay" "$RUN/moq-relay-base"
    chmod +x "$RUN/moq-relay-base"
else
    printf '\nBuilding relay binaries...\n'
fi
generate_certificate

CARGO_TARGET_DIR=$CURRENT_TARGET cargo build --locked --release -p moq-relay -p moq-bench
LOAD_BIN=$CURRENT_TARGET/release/moq-bench
HOST_CMD=("$LOAD_BIN" host)

if [[ -n $BASE ]]; then
    printf '\nRelay workloads: paired base/current\n'
    for ((round = 1; round <= ROUNDS; round++)); do
        if ((round % 2)); then order=(base current); else order=(current base); fi
        printf '%s\t%s\n' "$round" "${order[*]}" >>"$RUN/execution-order.tsv"
        for case in "${RELAY_CASES[@]}"; do
            for label in "${order[@]}"; do
                if [[ $label == base ]]; then relay=$RUN/moq-relay-base; else relay=$CURRENT_TARGET/release/moq-relay; fi
                run_case "$label/round-$round" "$relay" "$case"
            done
        done
    done
else
    run_relay_suite current "$CURRENT_TARGET/release/moq-relay"
fi

if [[ -n $BASE ]]; then
    python3 "$ROOT/bench/compare.py" "$RUN"
else
    print_current_relay
fi
