#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source test/lib/harness.sh

if [[ -z ${SOAK_BIN:-} ]]; then
    # moq-relay/jemalloc selects the relay's self dev-dependency, which this build omits.
    cargo build --locked -p moq-relay -p moq-bench --features jemalloc
    SOAK_BIN=$(cargo metadata --no-deps --format-version 1 |
        python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/debug
fi

# Give each backend its own harness teardown, even when the first fails.
backend=$1
if [[ $backend == both ]]; then
    # Cargo can replace either shared executable while the first backend runs.
    harness_begin soak-bin "just test soak"
    harness_stage bin/moq-relay "${RELAY_BIN:-$SOAK_BIN/moq-relay}"
    harness_stage bin/moq-bench "$SOAK_BIN/moq-bench"
    unset RELAY_BIN
    export SOAK_BIN="$HARNESS_RUN/bin"
    status=0
    for runtime in tokio uring; do
        bash test/soak/run.sh "$runtime" || {
            status=$?
            if ((status >= 128)); then exit "$status"; fi
        }
    done
    exit "$status"
fi
args=()
case "$backend" in
    tokio) args=(--runtime-workers 2) ;;
    uring) args=(--runtime-workers 1 --runtime-io-uring) ;;
    *)
        echo "expected tokio, uring or both" >&2
        exit 2
        ;;
esac
harness_begin soak "just test soak $backend"
harness_stage bin/moq-relay "${RELAY_BIN:-$SOAK_BIN/moq-relay}"
harness_stage bin/moq-bench "$SOAK_BIN/moq-bench"
harness_port relay
addr=127.0.0.1:$HARNESS_PORT
url=http://$addr
if harness_probe "$url/certificate.sha256"; then
    echo "another relay is listening on $addr" >&2
    exit 1
fi
export TOKIO_WORKER_THREADS=2
harness_spawn relay "$HARNESS_RUN/relay.log" env RUST_LOG=warn,moq_tokio::jemalloc=info \
    "MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:26,prof_prefix:$HARNESS_RUN/relay" \
    "$HARNESS_RUN/bin/moq-relay" test/steady/relay.toml --cache-duration 5s --listen "$addr" --web-http-listen "$addr" "${args[@]}"
relay=$HARNESS_PID
harness_ready "$url/certificate.sha256" 30 "$relay"
harness_endpoint relay "$url"
bench=("$HARNESS_RUN/bin/moq-bench" --connect "$url" --connect-websocket-enabled=false --startup 0s --report 200ms)
harness_spawn churn "$HARNESS_RUN/churn.log" "${bench[@]}" --publishers 2 --connections 6 --output "$HARNESS_RUN/churn.jsonl"
churn=$HARNESS_PID
harness_spawn publisher "$HARNESS_RUN/publisher.log" "${bench[@]}" --name late --broadcasts 1 --subscribe 0 --group-size 2
publisher=$HARNESS_PID
warmup=180
harness_spawn cycles "$HARNESS_RUN/cycles.log" env PYTHONPATH=test/lib python3 test/soak/cycles.py \
    "$HARNESS_RUN" "$relay" "$backend" "$warmup" "${bench[@]}"
harness_wait "$HARNESS_PID" || {
    tail -40 "$HARNESS_RUN/cycles.log" >&2
    exit 1
}
for pid in "$relay" "$churn" "$publisher"; do
    if harness_exited "$pid"; then
        echo "process $pid exited during soak" >&2
        exit 1
    fi
done
python3 test/lib/growth.py judge "$HARNESS_RUN/samples.jsonl" --warmup "$warmup" --max rss=65536 --max allocated=12288 \
    --max fds=0 --max tasks=0 --max worker_tasks=0 --min-samples 100 --report "$HARNESS_RUN/report.json"
