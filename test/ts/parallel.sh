#!/usr/bin/env bash
# Run independent MPEG-TS validation cases concurrently while retaining every
# case's result and log. Each case gets its own harness root, while the harness
# port allocator remains shared across checkouts and processes.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO=$(cd "$SCRIPT_DIR/../.." && pwd)
if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$REPO/sh/local.sh" bash "$0" "$@"
fi

usage() {
    echo "usage: $0 validation|coverage" >&2
    exit 2
}

[[ $# == 1 ]] || usage
mode=$1
case "$mode" in
    validation)
        cases=(
            controls
            pair-controls
            compliance
            fragment-pes
            private-pes
            mpeg2
            pmt-revision
            audio-scte35
            sections-clock
            pes-clock
            passthrough-capture
            passthrough-mpts
            late-join
            splice-back
            splice-forward
            restart
            keyframe-bursts
            broadcast-cpb
            full-leak
            full-multiplex
            headroom
            open-gop
            eit
            tstd
            table-alignment
            release-timing
            passthrough-release-timing
            congested
            overflowing
            passthrough-overflowing
            long-recovery
        )
        ;;
    coverage)
        cases=(
            hevc
            opus
            eac3
            clock-wrap
            captures
            srt
            srt-passthrough
            srt-release-timing
            srt-passthrough-release-timing
            srt-squeeze
            srt-passthrough-squeeze
        )
        ;;
    *)
        usage
        ;;
esac

# A comma-separated subset keeps local smoke checks focused without changing the
# CI case lists above. CI leaves this unset, so every listed case always runs.
if [[ -n "${TS_PARALLEL_CASES:-}" ]]; then
    IFS=, read -r -a cases <<<"$TS_PARALLEL_CASES"
fi

root=${HARNESS_RUNS:-$REPO/.tmp/harness}
mkdir -p "$root"
root=$(CDPATH='' cd -- "$root" && pwd)
suite=$(mktemp -d "$root/ts-parallel-$mode-XXXXXXXX")
chmod 700 "$suite"

run_case() {
    case "$1" in
        controls) just test ts-controls ;;
        pair-controls) just test ts-pair-controls ;;
        compliance) just test ts ;;
        fragment-pes) just test ts --fragment-pes ;;
        private-pes) just test ts --klv --strict ;;
        mpeg2) just test ts --mpeg2 ;;
        pmt-revision) just test ts --revision --strict ;;
        audio-scte35) just test ts --clockless audio-scte35 ;;
        sections-clock) just test ts --clockless sections ;;
        pes-clock) just test ts --clockless pes ;;
        passthrough-capture) just test ts-passthrough-capture ;;
        passthrough-mpts) just test ts --passthrough --mpts ;;
        late-join) just test ts --sim --mpts --program 2 --join 5 ;;
        splice-back) just test ts --passthrough --splice ;;
        splice-forward) just test ts --passthrough --splice forward ;;
        restart) just test ts --passthrough --restart 10 ;;
        keyframe-bursts) just test ts --bitrate 2000000 ;;
        broadcast-cpb) just test ts --hrd ;;
        full-leak) just test ts --leak ;;
        full-multiplex) just test ts --full ;;
        headroom) just test ts --headroom ;;
        open-gop) just test ts --open-gop --strict ;;
        eit) just test ts-eit ;;
        tstd) just test ts-tstd ;;
        table-alignment) just test ts --pair ;;
        release-timing) just test ts --sim --duration 120 ;;
        passthrough-release-timing) just test ts --sim --passthrough --duration 120 ;;
        congested) just test ts --headroom --rate 7000000 --duration 120 ;;
        overflowing) MOQ_QUIC_CONGESTION_CONTROL=cubic just test ts --headroom --rate 7000000 --queue 250ms --duration 120 ;;
        passthrough-overflowing) MOQ_QUIC_CONGESTION_CONTROL=cubic just test ts --passthrough --rate 7000000 --queue 250ms --duration 120 ;;
        long-recovery) just rs ts-recovery ;;
        hevc) just test ts --video hevc ;;
        opus) just test ts --audio opus ;;
        eac3) just test ts --audio eac3 ;;
        clock-wrap) just test ts --wrap ;;
        captures) just test ts-captures ;;
        srt) just test ts --srt ;;
        srt-passthrough) just test ts --srt --passthrough ;;
        srt-release-timing) just test ts --sim --srt --duration 120 ;;
        srt-passthrough-release-timing) just test ts --sim --srt --passthrough --duration 120 ;;
        srt-squeeze) just test ts --srt --squeeze ;;
        srt-passthrough-squeeze) just test ts --srt --squeeze --passthrough ;;
        *)
            echo "error: unknown TS case '$1'" >&2
            return 2
            ;;
    esac
}

# Keep enough independent work in flight to use the runner without letting every
# FFmpeg and Rust process multiply the full CPU count. The runner's worker
# budget is the default, capped at eight, with an explicit override for profiling.
if [[ -n "${TS_PARALLELISM:-}" ]]; then
    jobs=$TS_PARALLELISM
else
    # Keep the default within the shared-host budget. CI and local runs derive
    # the host worker budget, while this runner remains capped at eight slots.
    source "$REPO/sh/workers.sh"
    jobs=$(moq_workers)
    ((jobs > 8)) && jobs=8
fi
[[ "$jobs" =~ ^[1-9][0-9]*$ ]] || {
    echo "error: TS_PARALLELISM must be a positive integer" >&2
    exit 2
}

pids=()
labels=()
logs=()

cleanup() {
    status=$?
    trap - EXIT INT TERM
    for pid in "${pids[@]}"; do
        kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    done
    for pid in "${pids[@]}"; do
        wait "$pid" 2>/dev/null || true
    done
    exit "$status"
}
trap cleanup EXIT INT TERM
trap 'exit 130' INT
trap 'exit 143' TERM

next=0
declare -A failed=()
while ((next < ${#cases[@]} || ${#pids[@]})); do
    while ((next < ${#cases[@]} && ${#pids[@]} < jobs)); do
        label=${cases[next]}
        log="$suite/$label.log"
        case_root="$suite/$label"
        mkdir -p "$case_root"
        echo "ts-parallel: start $label"
        set -m
        (
            export HARNESS_RUNS="$case_root"
            export LOCAL_SUPERVISED=1
            run_case "$label"
        ) </dev/null >"$log" 2>&1 &
        pids+=("$!")
        labels+=("$label")
        logs+=("$log")
        set +m
        next=$((next + 1))
    done

    # Bash 5.1's -p returns the PID that completed, so one short case does not
    # hold back the next launch while a 120-second clock-drift case runs.
    completed_pid=''
    if wait -n -p completed_pid; then
        status=0
    else
        status=$?
    fi
    found=-1
    for i in "${!pids[@]}"; do
        if [[ ${pids[i]} == "$completed_pid" ]]; then
            found=$i
            break
        fi
    done
    if ((found < 0)); then
        echo "error: wait returned an unknown PID '$completed_pid'" >&2
        exit 1
    fi
    label=${labels[found]}
    log=${logs[found]}
    if ((status == 0)); then
        echo "ts-parallel: pass $label"
    else
        echo "ts-parallel: FAIL $label (exit $status)" >&2
        failed[$label]=1
    fi
    cat "$log"
    unset 'pids[found]' 'labels[found]' 'logs[found]'
    pids=("${pids[@]}")
    labels=("${labels[@]}")
    logs=("${logs[@]}")
done

if ((${#failed[@]})); then
    # In table order, since the order cases finish in varies between runs.
    printf 'ts-parallel: failed cases:' >&2
    for label in "${cases[@]}"; do
        [[ -z "${failed[$label]:-}" ]] || printf ' %s' "$label" >&2
    done
    printf '\n' >&2
    echo "ts-parallel: logs retained in $suite" >&2
    exit 1
fi
if [[ "${HARNESS_KEEP:-0}" == 0 ]]; then
    rm -rf "$suite"
else
    echo "ts-parallel: logs retained in $suite"
fi
echo "ts-parallel: all ${#cases[@]} cases passed"
