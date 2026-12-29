#!/usr/bin/env bash
# Sourced by run.sh, which owns these process and output paths.
# shellcheck disable=SC2153,SC2154

# Set to a profile.py mode (lock, cpu, heap) to profile each workload's relay over its steady window.
PROFILE=
# The transport each workload dials: quic, or qmux over ws, wss, tcp, or tls.
TRANSPORT=quic
# The relay binds and the generator dials this literal address: dialing a name would cost the
# generator a blocking resolver thread per connection, skewing its thread and CPU samples.
RELAY_HOST=127.0.0.1

# The generator's --connect URL, then its other dial flags, one per line.
# The stream listener for wss, tcp, and tls takes the relay's port + 2; heap profiling owns port + 1.
relay_dial() {
    local port=$1
    case $TRANSPORT in
        # QUIC alone, so a slow handshake never races a WebSocket fallback onto another transport.
        quic) printf '%s\n' "https://$RELAY_HOST:$port" --connect-tls-insecure --connect-websocket-enabled=false ;;
        ws) printf '%s\n' "ws://$RELAY_HOST:$port" ;;
        tcp) printf '%s\n' "tcp://$RELAY_HOST:$((port + 2))" ;;
        wss | tls) printf '%s\n' "$TRANSPORT://$RELAY_HOST:$((port + 2))" --connect-tls-insecure ;;
        *)
            printf 'unknown relay transport: %s\n' "$TRANSPORT" >&2
            return 1
            ;;
    esac
}

relay_config() {
    local path=$1
    local port=$2
    local runtime=${3:-}
    local workers=${4:-1}
    local -a runtime_config stream_config

    case $runtime in
        '')
            runtime_config=()
            ;;
        tokio-shared)
            runtime_config=(
                ''
                '[runtime]'
                'workers = "shared"'
            )
            ;;
        tokio-workers)
            runtime_config=(
                ''
                '[runtime]'
                "workers = $workers"
                'pin = false'
            )
            ;;
        io-uring-workers)
            runtime_config=(
                ''
                '[runtime]'
                "workers = $workers"
                'pin = false'
                'io_uring = true'
            )
            ;;
        *)
            printf 'unknown relay runtime: %s\n' "$runtime" >&2
            return 1
            ;;
    esac

    # QUIC and plain WebSocket are always served, so every transport runs beside the same listeners.
    case $TRANSPORT in
        quic | ws) stream_config=() ;;
        tcp | tls)
            stream_config=(
                ''
                '[listen.tcp]'
                "bind = \"$RELAY_HOST:$((port + 2))\""
            )
            if [[ $TRANSPORT == tls ]]; then
                stream_config+=('tls = true')
            else
                stream_config+=('tls = false')
            fi
            ;;
        wss)
            stream_config=(
                ''
                '[web.https]'
                "listen = \"$RELAY_HOST:$((port + 2))\""
                "cert = [\"$RUN/localhost.crt\"]"
                "key = [\"$RUN/localhost.key\"]"
            )
            ;;
        *)
            printf 'unknown relay transport: %s\n' "$TRANSPORT" >&2
            return 1
            ;;
    esac

    printf '%s\n' \
        '[log]' \
        'level = "warn"' \
        '' \
        '[listen]' \
        "bind = \"$RELAY_HOST:$port\"" \
        "tls.cert = [\"$RUN/localhost.crt\"]" \
        "tls.key = [\"$RUN/localhost.key\"]" \
        '' \
        '[web.http]' \
        "listen = \"$RELAY_HOST:$port\"" \
        "${stream_config[@]}" \
        '' \
        '[auth]' \
        'public = ""' \
        "${runtime_config[@]}" >"$path"
    if [[ $PROFILE == heap || ${IDLE:-false} == true ]]; then
        # Its /sessions list counts live sessions, and shows when the load's have all gone.
        printf '%s\n' '' '[internal]' "listen = \"$RELAY_HOST:$((port + 1))\"" >>"$path"
    fi
}

# A connect can succeed against somebody else's listener while our child is alive.
# Check both sockets on the actual relay PID before treating that probe as readiness.
relay_owns_port() {
    "${BENCH_XTASK:-$ROOT/sh/xtask}" harness owns "$1" "$2" "$TRANSPORT"
}

start_relay() {
    # Keep teardown independent of Cargo output eviction for the entire run.
    local helper
    if [[ ! -x "$RUN/xtask" ]]; then
        helper=${BENCH_XTASK:-$("$ROOT/sh/xtask")} || return
        ln -L "$helper" "$RUN/xtask" 2>/dev/null || cp -L "$helper" "$RUN/xtask" || return
    fi
    BENCH_XTASK="$RUN/xtask"
    local relay=$1
    local directory=$2
    local runtime=${3:-}
    local workers=${4:-1}
    local attempt port config log
    local -a environment=(RUST_LOG=warn)

    case $runtime in
        tokio-shared)
            environment+=("TOKIO_WORKER_THREADS=$workers")
            ;;
        tokio-workers | io-uring-workers)
            environment+=(TOKIO_WORKER_THREADS=1)
            ;;
    esac
    if [[ $PROFILE == heap ]]; then
        # Sample from startup, so the first snapshot holds the idle heap, and accumulate
        # allocations so two snapshots bound the churn between them. One sample per 64 KiB
        # allocated, not jemalloc's 512 KiB default, gives a 5 s window enough stacks.
        # An idle relay allocates little, so it affords 4 KiB: sites of a few hundred bytes show.
        mkdir -p "$directory/heap"
        local sample=16
        if [[ ${IDLE:-false} == true ]]; then sample=12; fi
        environment+=("MALLOC_CONF=prof:true,prof_active:true,prof_accum:true,lg_prof_sample:$sample,prof_prefix:$directory/heap/jeprof")
    fi

    if ! command -v lsof >/dev/null; then
        printf 'relay socket ownership requires lsof; run through nix develop\n' >&2
        return 1
    fi

    for attempt in {1..5}; do
        # Below the ephemeral ranges (Linux 32768+, macOS 49152+), where every client socket
        # on a busy machine competes for the port; port + 1 and + 2 stay below too.
        port=$((20000 + (RANDOM % 12000)))
        config=$directory/relay-$attempt.toml
        log=$directory/relay-$attempt.log
        relay_config "$config" "$port" "$runtime" "$workers"

        local -a affinity=()
        if [[ ${PIN_CPUS:-false} == true ]]; then
            affinity=(taskset -c "$BENCH_RELAY_CPUS")
        fi
        "$BENCH_XTASK" harness spawn -- env "${environment[@]}" "${affinity[@]}" "$relay" "$config" >"$log" 2>&1 &
        RELAY_PID=$!

        for _ in {1..100}; do
            if ! kill -0 "$RELAY_PID" 2>/dev/null; then
                wait "$RELAY_PID" 2>/dev/null || true
                RELAY_PID=
                break
            fi
            if (: <>"/dev/tcp/$RELAY_HOST/$port") 2>/dev/null && relay_owns_port "$RELAY_PID" "$port"; then
                # Sockets bind before workers spawn. Use the same readiness window
                # to verify the backend and count rather than accepting a fallback.
                if [[ $runtime != tokio-workers && $runtime != io-uring-workers ]] ||
                    python3 "$ROOT/bench/runtime.py" "$RELAY_PID" "$runtime" "$workers" \
                        "$directory/runtime.json" 2>"$directory/runtime.log"; then
                    RELAY_PORT=$port
                    return 0
                fi
            fi
            sleep 0.1
        done

        if [[ -n $RELAY_PID ]]; then
            "$BENCH_XTASK" harness stop "$RELAY_PID" 2>/dev/null || true
            wait "$RELAY_PID" 2>/dev/null || true
            RELAY_PID=
        fi
    done

    printf 'relay failed to start:\n' >&2
    cat "$log" >&2
    if [[ -f $directory/runtime.log ]]; then cat "$directory/runtime.log" >&2; fi
    return 1
}

stop_relay() {
    if [[ -z $RELAY_PID ]]; then
        return 0
    fi

    local status=0
    local signaled=false
    if kill -0 "$RELAY_PID" 2>/dev/null && "$BENCH_XTASK" harness stop "$RELAY_PID" 2>/dev/null; then
        signaled=true
    fi
    wait "$RELAY_PID" 2>/dev/null || status=$?
    RELAY_PID=

    if [[ $signaled == true ]] && ((status == 0 || status == 143)); then
        return 0
    fi

    printf 'relay exited during workload (status %d)\n' "$status" >&2
    return 1
}

summarize_load() {
    local stats=$1
    local output=$2
    local workload=$3

    # Split confirmed loss at the throughput boundary, keeping lifetime loss for comparison.
    jq --binary -s --arg workload "$workload" --arg transport "$TRANSPORT" '
		def loss($lost; $expected):
			{groups_lost: $lost, groups_expected: $expected,
			 loss_pct: (if $expected == 0 then 0 else $lost * 100 / $expected end)};
		if length < 2 then error("load benchmark produced fewer than two samples") else . end
		| .[-1] as $last
		| ($last.timestamp_ms - 5000) as $floor
		| map(select(.timestamp_ms >= $floor))
		| .[0] as $first
		| .[-1] as $last
		| (($last.timestamp_ms - $first.timestamp_ms) / 1000) as $seconds
		| if $seconds <= 0 then error("load benchmark time did not advance")
		elif $last.frames_recv <= $first.frames_recv then error("load benchmark delivered zero frames")
		elif $last.bytes_sent < $first.bytes_sent or $last.bytes_recv < $first.bytes_recv
			then error("load benchmark counters moved backwards")
		elif $last.latency_p50_ms == null or $last.latency_p99_ms == null
			or $last.latency_p50_ms < 0 or $last.latency_p99_ms < $last.latency_p50_ms
			then error("load benchmark latency sample is invalid")
		else {
			workload: $workload,
			transport: $transport,
			throughput_window_start_ms: $first.timestamp_ms,
			throughput_window_end_ms: $last.timestamp_ms,
			latency_scope: "cumulative lifetime",
			groups_recovered: ($last.groups_recovered // 0),
			messages: ($last.messages // 0),
			ramp: loss($first.groups_lost; $first.groups_expected),
			steady: loss($last.groups_lost - $first.groups_lost; $last.groups_expected - $first.groups_expected),
			loss_scope: "cumulative lifetime",
			send_mbps: (($last.bytes_sent - $first.bytes_sent) * 8 / $seconds / 1000000),
			recv_mbps: (($last.bytes_recv - $first.bytes_recv) * 8 / $seconds / 1000000),
			send_fps: (($last.frames_sent - $first.frames_sent) / $seconds),
			recv_fps: (($last.frames_recv - $first.frames_recv) / $seconds),
			loss_pct: (if $last.groups_expected == 0 then 0 else
				($last.groups_lost * 100 / $last.groups_expected)
			end),
			latency_p50_ms: $last.latency_p50_ms,
			latency_p99_ms: $last.latency_p99_ms
		}
		end
	' "$stats" >"$output"
}

add_host_summary() {
    local host=$1
    local summary=$2
    local relay=$3
    local -a generator=("${@:4}")
    python3 "${ROOT:-.}/bench/summary.py" host "$host" "$summary" "$relay" "${generator[@]}"

}

# Provenance only: shows whether paired base and current generators dialed alike.
record_dial() {
    local summary=$1 flags
    # One argument, since jq would parse the dashed flags as its own options.
    flags=$(printf '%s\n' "${@:2}")
    jq --binary --arg host "$RELAY_HOST" --arg flags "$flags" \
        '.dial = {host: $host, flags: ($flags | split("\n") | map(select(. != "")))}' \
        "$summary" >"$summary.tmp"
    mv "$summary.tmp" "$summary"
}

run_workload() {
    local label=$1
    local relay=$2
    local workload=$3
    local runtime=${4:-}
    local workers=${5:-1}
    local -a overrides=("${@:6}")
    local directory=$RUN/relay/$label/$workload
    local stats=$directory/load.jsonl
    local host=$directory/host.jsonl
    local summary=$directory/summary.json
    local config=$ROOT/bench/workloads/$workload.toml

    if [[ $workload =~ ^churn-([0-9]+)-([0-9]+)$ ]]; then
        local publishers=${BASH_REMATCH[1]} subscribers=${BASH_REMATCH[2]}
        config=$ROOT/bench/workloads/churn.toml
        overrides+=(--publishers "$publishers" --connections "$((publishers + subscribers))")
    fi
    if [[ ! -f $config ]]; then
        printf 'unknown relay workload: %s\n' "$workload" >&2
        return 1
    fi

    # An idle workload delivers nothing: it reports memory per connection, not throughput.
    local IDLE=false startup=2s
    if [[ $workload == idle ]]; then
        IDLE=true startup=10s
    fi

    mkdir -p "$directory"
    start_relay "$relay" "$directory" "$runtime" "$workers"

    local relay_pid=$RELAY_PID generator_pid='' finished url
    local profile=$directory/$PROFILE
    local -a dial
    # Captured first: a failed process substitution would not stop the workload.
    url=$(relay_dial "$RELAY_PORT") || return
    mapfile -t dial <<<"$url"
    url=${dial[0]}
    dial=("${dial[@]:1}")
    local -a load=("$LOAD_BIN" --file "$config"
        --connect "$url" "${dial[@]}" --name "bench-$label-$workload" --startup "$startup" --report 500ms
        --output "$stats" "${overrides[@]}")

    local sessions="http://$RELAY_HOST:$((RELAY_PORT + 1))/sessions"
    local -a report=() dumps=()
    if [[ $IDLE == true ]]; then
        python3 "$ROOT/bench/profile.py" baseline "$relay_pid" "$directory"
        report=(--idle "$directory/idle.json")
    fi
    if [[ $PROFILE == heap ]]; then
        python3 "$ROOT/bench/profile.py" snapshot "$relay_pid" "$profile" before
        dumps=(--heap "$profile")
    fi
    if [[ $(uname -s) == Linux ]]; then
        # The sampler owns the measurement lifetime. The generator runs until
        # interrupted after sampling, so its normal exit cannot race /proc reads.
        local -a affinity=()
        if [[ ${PIN_CPUS:-false} == true ]]; then
            affinity=(taskset -c "$BENCH_GENERATOR_CPUS")
        fi
        "${affinity[@]}" "${load[@]}" >"$directory/load.log" 2>&1 &
        LOAD_PID=$!
        generator_pid=$LOAD_PID
        local duration=10s
        if [[ $PROFILE == instructions ]]; then duration=19s; fi
        local -a sampler=("${HOST_CMD[@]}" --pid "$relay_pid" --pid "$generator_pid" --threads
            --interval 500ms --duration "$duration" --output "$host")
        if [[ $IDLE == true ]]; then
            sampler=(python3 "$ROOT/bench/profile.py" idle "$relay_pid" "$directory" "$stats" "$sessions" "${dumps[@]}")
        fi
        "${sampler[@]}" >"$directory/host.log" 2>&1 &
        HOST_PID=$!
        # The second half of the host window, matching the summary's throughput window.
        # Its own process group, so cleanup also stops perf and its workload.
        case $IDLE/$PROFILE in
            false/instructions)
                setsid python3 "$ROOT/bench/instructions.py" capture "$relay_pid" "$profile" \
                    --delay 7 --duration 5 >"$directory/profile.log" 2>&1 &
                PROFILE_PID=$!
                ;;
            false/lock | false/cpu)
                setsid python3 "$ROOT/bench/profile.py" "$PROFILE" "$relay_pid" "$profile" --delay 5 --duration 5 \
                    >"$directory/profile.log" 2>&1 &
                PROFILE_PID=$!
                ;;
            false/heap)
                setsid python3 "$ROOT/bench/profile.py" snapshot "$relay_pid" "$profile" steady-start steady-end \
                    --delay 5 --interval 5 >"$directory/profile.log" 2>&1 &
                PROFILE_PID=$!
                ;;
        esac
        if ! wait -n -p finished "$HOST_PID" "$LOAD_PID"; then
            cat "$directory/host.log" "$directory/load.log" >&2
            return 1
        fi
        if [[ $finished != "$HOST_PID" ]]; then
            printf 'load generator exited before sampling completed\n' >&2
            return 1
        fi
        HOST_PID=
        if [[ -n ${PROFILE_PID:-} ]]; then
            if ! wait "$PROFILE_PID"; then
                cat "$directory/profile.log" >&2
                return 1
            fi
            PROFILE_PID=
        fi
        kill -INT "$LOAD_PID"
        if ! wait "$LOAD_PID"; then
            cat "$directory/load.log" >&2
            return 1
        fi
        LOAD_PID=
    elif ! "${load[@]}" --duration 10s >"$directory/load.log" 2>&1; then
        cat "$directory/load.log" >&2
        return 1
    fi
    if [[ $PROFILE == heap ]]; then
        # Thousands of closed QUIC connections drain briefly after their sessions leave the list.
        local drain=0
        if [[ $IDLE == true ]]; then drain=2; fi
        python3 "$ROOT/bench/profile.py" snapshot "$relay_pid" "$profile" teardown --delay "$drain" \
            --settled "$sessions"
    fi
    stop_relay
    if [[ $PROFILE == instructions ]]; then
        python3 "$ROOT/bench/instructions.py" report "$profile" "$stats"
    fi
    if [[ $PROFILE == heap ]]; then
        python3 "$ROOT/bench/profile.py" heap "$relay" "$profile" "${report[@]}"
    fi
    if [[ $IDLE == true ]]; then return; fi

    if [[ -s $host ]]; then
        python3 "$ROOT/bench/summary.py" align "$host" "$stats" "$directory/load-window.jsonl"
        summarize_load "$directory/load-window.jsonl" "$summary" "$workload"
        add_host_summary "$host" "$summary" "$relay_pid" "$generator_pid"
    else
        summarize_load "$stats" "$summary" "$workload"
    fi
    record_dial "$summary" "${dial[@]}"

}

# Run one `transport/workload` case; its results land under relay/<label>/<transport>/<workload>.
run_case() {
    local label=$1 relay=$2 case=$3
    TRANSPORT=${case%%/*}
    run_workload "$label/$TRANSPORT" "$relay" "${case#*/}"
    TRANSPORT=quic
}

run_relay_suite() {
    local label=$1
    local relay=$2
    local case
    printf '\nRelay workloads: %s\n' "$label"
    for case in "${RELAY_CASES[@]}"; do
        run_case "$label" "$relay" "$case"
    done
}
