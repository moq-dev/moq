#!/usr/bin/env bash
# Keep benchmark builds together while unrelated weekly workloads run independently.
set -euo pipefail

usage='usage: just gh nightly rust-test|rust-test-apps|rust-bench|rust-session|rust-track|rust-shared|rust-relay|rust-relay-burst|rust-relay-sim|rust-gateways|rust-extra|rust-standalone|rust-uring|js|bindings'
if [[ $# != 1 ]]; then
    echo "$usage" >&2
    exit 2
fi
# The measured groups write a report for the benchmark site; bindings run as an
# unmeasured smoke check (see bench/README.md).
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
# machine; `previous-nightly` is the commit of the last scheduled run of this group on main.
base=
if [[ -n ${BENCH_BASE:-} ]]; then
    if [[ $report != rust ]]; then
        echo "nightly: BENCH_BASE applies only to the Rust bench groups" >&2
        exit 2
    fi
    if [[ $BENCH_BASE == previous-nightly ]]; then
        BENCH_BASE=$(bash "$(dirname "${BASH_SOURCE[0]}")/previous-nightly.sh") || exit 1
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
    # Removed on exit: fixtures, and the builds that tell why a pair failed, which a group's labels share.
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
fi

if [[ -n $report ]]; then
    root=$(git rev-parse --show-toplevel)
    out=${BENCH_RESULTS:-$root/target/bench/nightly/$1}
    mkdir -p "$out"
    rm -rf "$out/report.json" "$out/paired.json" "$out/unpaired" "$out/rebuilt" "$out/raw" "$out/swole" "$out/commit"
    mkdir -p "$out/raw" "$out/swole"
    # The commit measured, for the report to label its times with however the checkout moves.
    git -C "$root" rev-parse HEAD >"$out/commit"
fi

# swole can't run a base built with another swole, so such a base is paired as a commit holding
# this tree's, which `rebuilt` maps back to the base for the report (see bench/swole_base.py).
tools=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../bench" && pwd)
pair=$base
if [[ -n $base ]]; then
    if ! pair=$(python3 "$tools/swole_base.py" commit "$base"); then
        echo "nightly: cannot give $base this commit's swole; pairing it with its own" >&2
        pair=$base
    elif [[ $pair != "$base" ]]; then
        echo "nightly: pairing with $pair, which is $base with this commit's swole"
        echo "$pair $base" >"$out/rebuilt"
    fi
fi

# shellcheck source=sh/checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

# Time one label's benchmarks with swole, paired with the base when there is one, keeping
# every measure in its report (see bench/README.md). When a pair fails, as when the base's
# benchmark panics, the head is timed alone: if that passes, the label is listed in
# `unpaired` so the night keeps its trend points and the gate fails after the upload. A base
# whose benchmarks compile with its own swole but not with this commit's is listed as `swole`.
swole() {
    local label=$1
    shift
    local bench=(nix run "$root#swole" -- bench)
    local args=(--report "$out/swole/$label.json" -- --locked "$@")
    if [[ -z $base ]]; then
        run "${bench[@]}" "${args[@]}"
        return
    fi
    # A base before the rename to `_fuzz` names the feature `fuzz` (see bench/legacy_fuzz.py).
    local paired=() previous=
    for arg in "${args[@]}"; do
        if [[ $previous == --features ]]; then arg=$(python3 "$tools/legacy_fuzz.py" "$base" "$arg"); fi
        paired+=("$arg") previous=$arg
    done
    "${bench[@]}" "$pair" "${paired[@]}" && return
    echo "nightly: $label failed paired with $base; timing its head alone"
    if "${bench[@]}" "${args[@]}"; then
        local reason=failed
        # The Cargo arguments follow `--report <file> --`.
        if python3 "$tools/swole_base.py" mismatch "$scratch" "$base" "${paired[@]:3}"; then
            reason=swole
            echo "nightly: $label's pair was skipped: $base cannot build with this commit's swole"
        fi
        echo "$base $label $reason" >>"$out/unpaired"
    else
        failed+=("${bench[*]} ${args[*]}")
    fi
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

case "$1" in
    # Ignored benchmark tests under nextest, all in release builds and one at a time, so
    # none measures beside another. Each prints CSV tables whose unit-suffixed columns
    # the report records (see bench/README.md). A release build links every test binary
    # with fat LTO, so each group is one build of only the targets holding its benchmarks,
    # and the transport stack and the crates above it split across jobs.
    rust-test)
        export NEXTEST_PROFILE=bench NEXTEST_TEST_THREADS=1
        nextest just rs bench-tests --no-fail-fast --run-ignored only \
            -p moq-bench -p kongest -p kuic -p kixel-net -p moq-net -p moq-tokio -p moq-uring \
            --features moq-net/async,kongest/lab --lib --bin moq-bench --test integration \
            -E 'test(benchmark_observation_contention) | test(benchmark_readiness_establishment) | test(benchmark_per_packet) | test(benchmark_feed_fetch_wakes) | test(=mesh_sweep::benchmark_route_mesh) | test(benchmark_route_rules) | test(benchmark_route_churn) | test(benchmark_receive_credit) | test(benchmark_receive_windows) | test(benchmark_join_lag) | test(benchmark_datagram_delivery) | test(benchmark_socket_queues)'
        ;;
    rust-test-apps)
        export NEXTEST_PROFILE=bench NEXTEST_TEST_THREADS=1
        nextest just rs bench-tests --no-fail-fast --run-ignored only \
            -p moq-audio -p moq-mux -p libmoq -p moq-relay -p moq-cli -p moq-ffi \
            --features moq-audio/playback,moq-audio/filter --lib --bin moq \
            -E 'test(benchmark_mixer_callbacks) | test(benchmark_resampler) | test(benchmark_chain_per_source) | test(benchmark_raw_audio) | test(benchmark_damage_pid_fanout) | test(benchmark_pes_staging) | test(benchmark_handles) | test(benchmark_stream_import) | test(benchmark_timebase_reservation_fanout)'
        ;;
    # Cargo bench targets of swole's harness. A paired run builds and times each group
    # twice, so the groups split across jobs to fit an hour each.
    # moq-net's session and track targets hold most of its benchmarks, many with setups of
    # seconds that each side's process runs, so each takes a job of its own.
    rust-bench)
        # `_fuzz` exposes moq-net's codec benches, and kuic's plaintext crypto in rust-shared.
        swole net -p moq-net --features moq-net/_fuzz \
            --bench origin --bench viewers --bench announce --bench synced --bench interests \
            --bench routes --bench codec --bench parameters --bench varint --bench frame --bench ranges \
            --bench backing --bench claims --bench group --bench tracks --bench demand --bench tail --bench publisher \
            --bench priority --bench schedule --bench stats --bench prefixes --bench refresh \
            --bench bandwidth --bench retirement --bench auth --bench memory --bench path --bench canonical \
            --bench edges --bench standby --bench fill --bench rivals --bench opens
        swole kio -p kio --bench tasks --bench task_capacity --bench waiter --bench channel --bench contended
        ;;
    rust-session)
        swole net-session -p moq-net --features moq-net/_fuzz --bench session
        ;;
    rust-track)
        swole net-track -p moq-net --features moq-net/_fuzz --bench track --bench contended
        ;;
    rust-shared)
        # One invocation unifies this release build instead of rebuilding shared crates
        # independently for each target. Keep the explicit targets: --benches would add coverage.
        swole shared -p moq-relay -p moq-stats -p moq-mux -p moq-uring \
            -p kuic --features moq-stats/bench,kuic/_fuzz \
            --bench http_idle --bench auth --bench http_auth --bench producer_tick --bench decode --bench aggregate \
            --bench catalog --bench ts_schedule --bench export --bench containers \
            --bench worker_turns \
            --bench streams --bench receive --bench endpoint --bench wire
        ;;
    rust-relay)
        RECONNECT_BURST_CLIENTS=100 swole relay -p moq-relay --features test-support \
            --bench session --bench relay_endpoints --bench relay_reconnect_burst
        ;;
    # The larger reconnect-burst fleets, timed alone: a 10,000-client call takes half a minute
    # and 4 GiB, which a paired run's samples cannot fit in the hour.
    rust-relay-burst)
        # The 100k activity fixture exceeds the hosted runner's 16 GiB. Keep it in the local sweep.
        ACTIVITY_PUBLISHERS=10000 RECONNECT_BURST_CLIENTS=1000,10000 swole relay-burst -p moq-relay --features test-support \
            --bench relay_reconnect_burst --bench activity
        ;;
    # Relays on simulated QUIC, every call a whole seeded run of seconds, so it takes its own
    # hour and times its head alone: a paired run outgrows it.
    rust-relay-sim)
        swole relay-sim -p moq-relay --features test-support --bench relay_sim
        ;;
    rust-gateways)
        swole hls -p moq-hls --bench hls_export
        swole srt -p moq-srt --bench srt_gateway
        swole webrtc -p moq-webrtc --bench webrtc_gateway
        swole rtmp -p moq-rtmp --bench rtmp_gateway
        swole rtsp -p moq-rtsp --bench rtsp_ingest
        ;;
    # Keep added coverage out of the rust-bench and rust-shared legs. A paired run of it
    # outgrew one hour, so it splits in two of about equal build time: rust-extra's
    # unified build and audio-capture, and rust-standalone's targets that each need a
    # build of their own.
    rust-extra)
        swole extra -p moq-e2ee -p moq-json -p moq-archive -p moq-watch -p moq-mux -p moq-audio \
            -p kuic -p kuic-sock -p moq-tokio -p moq-transcode -p moq-hls -p moq-video \
            --features moq-json/bench,kuic/_fuzz,moq-video/openh264 \
            --bench protect --bench codec --bench table --bench allocations --bench window \
            --bench producer --bench archive_consumer --bench play_buffer --bench jitter --bench sync --bench decode_clock --bench ts_programs --bench ts_video --bench media_paths \
            --bench admission --bench bus --bench batches --bench parameter_sets --bench sent_packets --bench demux --bench receive_bursts --bench ladder --bench fanout --bench simulation --bench tokio_connect --bench include \
            --bench crypto --bench frames --bench mux --bench dos \
            --bench openh264 --bench convert
        swole audio-capture -p moq-audio --features capture --bench capture
        ;;
    # qmux and moq-auth are selected by manifest, which swole finds in the base's worktree
    # only by an absolute path.
    rust-standalone)
        swole qmux --manifest-path "$root/rs/qmux/Cargo.toml" --bench receive
        swole msf -p moq-msf --bench catalog
        # moq-gst's catalog bench shares a target name with moq-mux's, so it runs on its own.
        swole gst -p moq-gst --bench catalog
        # moq-auth's published release is its own dev-dependency, so `-p moq-auth` is ambiguous.
        # One fixture for every process on both sides, so each verifies the same keys and
        # tokens and none regenerates them.
        export VERIFY_FIXTURE=$scratch/verify
        swole auth --manifest-path "$root/rs/moq-auth/Cargo.toml" --bench verify --bench jwt
        ;;
    rust-uring)
        # One run per target makes an unsupported/skipped ring fail report
        # validation instead of hiding behind the Tokio target's measurements.
        for target in udp_tokio udp_uring echo_quic session_lite unreachable_dials timers web_headers; do
            swole "uring-$target" -p moq-uring --bench "$target"
        done
        ;;
    js)
        for benchmark in broadcasts requests fills fill-probe forward reader frames drift ledger bandwidth replay varint lite-varint track resume priority subscribe-drop drop-drain window-drop publisher-update refresh observed compression datagrams routed-claims consume-claims origin-claims exact-claims initial-listing watches timed-joins; do
            javascript "$benchmark" just js bench "$benchmark"
        done
        javascript video-fanout just js video-fanout-bench
        javascript qmux-record just js qmux-record-bench
        javascript qmux-datagrams just js qmux-datagrams-bench
        javascript cmaf just js cmaf-bench
        javascript e2ee just js e2ee-bench
        javascript json-stream just js json-stream-bench
        javascript signals just js signals-bench
        javascript json-codec just js json-codec-bench
        javascript json-parse just js json-parse-bench
        javascript slow-group just js slow-group-bench
        javascript buffered just js buffered-bench
        javascript jitter just js jitter-bench
        javascript audio-warmup just js audio-warmup-bench
        javascript audio-support just js audio-support-bench
        javascript clock just js clock-bench
        javascript room just js room-bench
        javascript auth just js auth-bench
        javascript stats just js stats-bench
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
