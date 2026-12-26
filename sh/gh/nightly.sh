#!/usr/bin/env bash
# Keep benchmark builds together while unrelated weekly workloads run independently.
set -euo pipefail

usage='usage: just gh nightly rust-test|rust-test-apps|rust-bench|rust-session|rust-track|rust-shared|rust-relay|rust-relay-burst|rust-relay-sim|rust-gateways|rust-extra|rust-standalone|rust-uring|js|bindings'
if [[ $# != 1 ]]; then
    echo "$usage" >&2
    exit 2
fi
# The measured groups write a report for the benchmark site; bindings run as an
# unmeasured smoke check (see bench/bindings/README.md).
case "$1" in
    bindings) report= ;;
    rust-bench | rust-session | rust-track | rust-shared | rust-relay | rust-relay-burst | rust-relay-sim | rust-gateways | rust-extra | rust-standalone | rust-uring) report=rust ;;
    rust-test | rust-test-apps) report=rust-test ;;
    js) report=js ;;
    *)
        echo "$usage" >&2
        exit 2
        ;;
esac

# BENCH_BASE pairs every Rust benchmark with its build at that revision, timed on the same
# machine. Without it, as on Weekly's schedule, this commit is timed alone.
base=
if [[ -n ${BENCH_BASE:-} ]]; then
    if [[ $report != rust ]]; then
        echo "nightly: BENCH_BASE applies only to the Rust bench groups" >&2
        exit 2
    fi
    if [[ ${GITHUB_ACTIONS:-} == true ]]; then
        # Weekly builds and runs the base in a job holding `id-token: write`, whose OIDC token
        # Kixel Quest's cache exchanges trust for a protected-`main` run, so only main's reviewed
        # history may run there. Its full checkout already holds that history, so the base
        # resolves without a fetch, which a crafted refspec could aim at origin/main itself.
        if ! base=$(git rev-parse --verify --quiet "$BENCH_BASE^{commit}") ||
            ! git merge-base --is-ancestor "$base" refs/remotes/origin/main; then
            echo "nightly: BENCH_BASE $BENCH_BASE is not in origin/main's history" >&2
            exit 1
        fi
    elif ! base=$(git rev-parse --verify --quiet "$BENCH_BASE^{commit}"); then
        # A shallow local checkout may lack the base. Fetching a branch name only updates
        # FETCH_HEAD, so the base is passed on as the commit it resolved to.
        git fetch --no-tags --depth=1 origin "$BENCH_BASE"
        base=$(git rev-parse --verify 'FETCH_HEAD^{commit}')
    fi
fi

# Timed under the host's benchmark lock, as `just bench` is, so another session's benchmark
# never loads the host during a sample. Taken before the reports reset, so a second run of the
# same group waits instead of deleting the first one's reports.
if [[ $report == rust ]]; then
    # shellcheck source=bench/lock.sh
    source "$(dirname "${BASH_SOURCE[0]}")/../../bench/lock.sh"
    bench_lock "$0" "$@"
fi

if [[ -n $report ]]; then
    root=$(git rev-parse --show-toplevel)
    out=${BENCH_RESULTS:-$root/target/bench/nightly/$1}
    mkdir -p "$out"
    rm -rf "$out/report.json" "$out/paired.json" "$out/unpaired" "$out/raw" "$out/swole" "$out/commit"
    mkdir -p "$out/raw" "$out/swole"
    # The commit measured, for the report to label its times with however the checkout moves.
    git -C "$root" rev-parse HEAD >"$out/commit"
fi

# shellcheck source=sh/checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

# Time one label's benchmarks with swole, paired with the base when there is one, keeping
# every measure in its report (see bench/weekly/README.md). When a pair fails, as when the base's
# benchmark panics, the head is timed alone: if that passes, the label is listed in
# `unpaired` so the night keeps its trend points and the gate fails after the upload.
swole() {
    local label=$1
    shift
    local bench=(nix run "$root#swole" -- bench)
    local args=(--report "$out/swole/$label.json" -- --locked "$@")
    if [[ -z $base ]]; then
        run "${bench[@]}" "${args[@]}"
        return
    fi
    "${bench[@]}" "$base" "${args[@]}" && return
    echo "nightly: $label failed paired with $base; timing its head alone"
    if "${bench[@]}" "${args[@]}"; then
        echo "$base $label" >>"$out/unpaired"
    else
        failed+=("${bench[*]} ${args[*]}")
    fi
}

# Time each of the group's labels (see sh/gh/benches.py).
benches() {
    local line words
    for line in "${runs[@]}"; do
        IFS=$'\t' read -ra words <<<"$line"
        swole "${words[@]}"
    done
}

javascript() {
    local label=$1
    shift
    echo "nightly: $*"
    if ! "$@" | tee "$out/raw/$label.csv"; then failed+=("$*"); fi
}

# The bench nextest profile stores each test's printed tables in its JUnit report,
# which every run overwrites; keep each run's copy.
nextest() {
    local junit=${CARGO_TARGET_DIR:-$root/target}/nextest/bench/junit.xml report name
    rm -f "$junit"
    run "$@"
    if [[ ! -s $junit ]]; then
        failed+=("no JUnit report from: $*")
        return
    fi
    report=$out/raw/nextest-$((++nextest_runs)).xml
    mv "$junit" "$report"
    # A filter that matches nothing passes, as when its test needs a feature the build lacks.
    while read -r name; do
        if ! grep -qE "<testcase name=\"([^\"]*::)?$name(::[^\"]*)?\"" "$report"; then
            failed+=("no test ran for $name in: $*")
        fi
    done < <(grep -oE 'test\(=?[[:alnum:]_:]+\)' <<<"$*" | sed -E 's/^test\(=?//; s/\)$//')
}
nextest_runs=0

# Listed up front, where a failed discovery stops the group.
runs=()
if [[ $report == rust || $report == js ]]; then
    listed=$(python3 "$root/sh/gh/benches.py" "$1")
    mapfile -t runs <<<"$listed"
fi

case "$1" in
    # Ignored benchmark tests under nextest, all in release builds and one at a time, so
    # none measures beside another. Each prints CSV tables whose unit-suffixed columns
    # the report records (see bench/weekly/README.md). A release build links every test binary
    # with fat LTO, so each group is one build of only the targets holding its benchmarks,
    # and the transport stack and the crates above it split across jobs.
    rust-test)
        export NEXTEST_PROFILE=bench NEXTEST_TEST_THREADS=1
        nextest just rs bench-tests --no-fail-fast --run-ignored only \
            -p moq-bench -p kongest -p kuic -p kixel-net -p moq-net -p moq-tokio -p moq-uring \
            --features moq-net/async,kongest/lab --lib --bin moq-bench --test integration \
            -E 'test(benchmark_observation_contention) | test(benchmark_readiness_establishment) | test(benchmark_per_packet) | test(benchmark_feed_fetch_wakes) | test(=mesh_sweep::benchmark_route_mesh) | test(benchmark_route_changes) | test(benchmark_route_churn) | test(benchmark_receive_credit) | test(benchmark_receive_windows) | test(benchmark_join_lag) | test(benchmark_datagram_delivery) | test(benchmark_socket_queues)'
        ;;
    rust-test-apps)
        export NEXTEST_PROFILE=bench NEXTEST_TEST_THREADS=1
        nextest just rs bench-tests --no-fail-fast --run-ignored only \
            -p moq-audio -p moq-mux -p libmoq -p moq-relay -p moq-cli -p moq-ffi \
            --features moq-audio/playback,moq-audio/filter --lib --bin moq \
            -E 'test(benchmark_mixer_callbacks) | test(benchmark_resampler) | test(benchmark_chain_per_source) | test(benchmark_raw_audio) | test(benchmark_damage_pid_fanout) | test(benchmark_pes_staging) | test(benchmark_handles) | test(benchmark_stream_import) | test(benchmark_timebase_reservation_fanout)'
        ;;
    # Cargo bench targets of swole's harness, as sh/gh/benches.py finds them for the group. A
    # paired run builds and times each group twice, so the groups split across jobs to fit an
    # hour each, and one label unifies its packages in one release build instead of rebuilding
    # shared crates for each. They leave out the single-threaded targets without I/O that
    # sh/rs/instructions.sh counts exactly instead. moq-net's session and contended targets run
    # many setups of seconds in each side's process, so each takes a job of its own.
    # rust-extra and rust-standalone, whose targets each need a build of their own, hold what
    # outgrew the rust-bench and rust-shared legs. rust-uring runs one target at a time, so an
    # unsupported or skipped ring fails report validation instead of hiding behind the Tokio
    # target's measurements.
    rust-bench | rust-session | rust-track | rust-shared | rust-gateways | rust-extra | rust-uring)
        benches
        ;;
    rust-relay)
        RECONNECT_BURST_CLIENTS=100 benches
        ;;
    # The larger reconnect-burst fleets, timed alone: a 10,000-client call takes half a minute
    # and 4 GiB, which a paired run's samples cannot fit in the hour.
    rust-relay-burst)
        # The 100k activity fixture exceeds the hosted runner's 16 GiB. Keep it in the local sweep.
        ACTIVITY_PUBLISHERS=10000 RECONNECT_BURST_CLIENTS=1000,10000 benches
        ;;
    # Relays on simulated QUIC, every call a whole seeded run of seconds, so it takes its own
    # hour and times its head alone: a paired run outgrows it.
    rust-relay-sim)
        benches
        ;;
    rust-standalone)
        # One moq-auth fixture for every process on both sides, so each verifies the same keys
        # and tokens and none regenerates them.
        fixture=$(mktemp -d)
        trap 'rm -rf "$fixture"' EXIT
        VERIFY_FIXTURE=$fixture/verify benches
        ;;
    js)
        for line in "${runs[@]}"; do
            IFS=$'\t' read -r label script <<<"$line"
            javascript "$label" just js bench "$script"
        done
        ;;
    # Unmeasured smoke check of the binding benchmark runners at a token budget so they
    # keep working at this commit. Swift runs on macOS in a separate Weekly job.
    bindings)
        export MOQ_BENCH_SECONDS=0.05
        MOQ_BENCH_DIR=${BENCH_RESULTS:-$(git rev-parse --show-toplevel)/target/bench/nightly/bindings}
        export MOQ_BENCH_DIR
        rm -rf "$MOQ_BENCH_DIR"
        run just rs test -p moq-ffi --cargo-profile release -E 'test(bench::benchmark_ffi) | test(bench::benchmark_background)' --run-ignored only
        run just go bench -benchtime="${MOQ_BENCH_SECONDS}s"
        for runner in py kt cpp; do
            run just "$runner" bench
        done
        for result in rust-ffi rust-net rust-background go python kotlin cpp; do
            if [[ ! -s $MOQ_BENCH_DIR/$result.json ]]; then failed+=("no $MOQ_BENCH_DIR/$result.json"); fi
        done
        ;;
esac

finish

if [[ -n $report ]]; then
    just gh benchmark-report "$report" "$out" "$out/report.json"
fi
