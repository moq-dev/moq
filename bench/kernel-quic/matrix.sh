# Runs inside the VM (as `kq-matrix DIR`): every case of the matrix, kquic against kuic.
# DIR/bin/quic-bench is the kuic binary run.sh staged; results land in DIR/results/<case>/.
# KQ_ONLY, a regex over case names, narrows the matrix; KQ_REPS (default 3) repeats it, each
# repetition landing in DIR/results/<case>/<rep>/.

shared=$1
kuic=$shared/bin/quic-bench
results=$shared/results
only=${KQ_ONLY:-.}
reps=${KQ_REPS:-3}
rep=0
work=$(mktemp -d)
port=4443

test -x "$kuic" || {
    echo "kq-matrix: $kuic is missing; run bench/kernel-quic/run.sh" >&2
    exit 1
}
mkdir -p "$results"
# Every timestamp and pacing timer reads this clock; a fallback like acpi_pm traps to the host on each read.
clocksource=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)
if [[ $clocksource != kvm-clock ]]; then
    echo "kq-matrix: clocksource is $clocksource, not kvm-clock" >&2
    exit 1
fi

# A CA and a leaf for localhost: rustls refuses a CA certificate as the end entity.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 \
    -subj /CN=kq-bench-ca -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -subj /CN=localhost -keyout "$work/key.pem" -out "$work/leaf.csr" 2>/dev/null
printf 'subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\nbasicConstraints=critical,CA:FALSE\n' >"$work/leaf.ext"
openssl x509 -req -in "$work/leaf.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
    -days 2 -extfile "$work/leaf.ext" -out "$work/cert.pem" 2>/dev/null

# Sender namespace snd (10.0.0.1, veth vs) and receiver namespace rcv (10.0.0.2, veth vr).
ip netns add snd
ip netns add rcv
ip link add vs type veth peer name vr
ip link set vs netns snd
ip link set vr netns rcv
ip -n snd addr add 10.0.0.1/24 dev vs
ip -n rcv addr add 10.0.0.2/24 dev vr
for ns in snd rcv; do
    ip -n "$ns" link set lo up
done
ip -n snd link set vs up
ip -n rcv link set vr up

# The kernel's UDP buffers, sized for a 10 Gbit/s burst, for both stacks alike.
sysctl -q -w net.core.rmem_max=67108864 net.core.wmem_max=67108864

set_mtu() {
    ip -n snd link set vs mtu "$1"
    ip -n rcv link set vr mtu "$1"
}

clear_shaping() {
    tc -n snd qdisc del dev vs root 2>/dev/null || true
    tc -n rcv qdisc del dev vr root 2>/dev/null || true
}

# 20 ms each way, and a deep bottleneck queue on the sender (bufferbloat: queue until drop).
# The rate starts at 6 Mbit/s, drops to 2 Mbit/s at 10 s, and recovers at 20 s.
bloat_limit=750000
shape_bloat() {
    tc -n rcv qdisc add dev vr root netem delay 20ms limit 100000
    tc -n snd qdisc add dev vs root handle 1: netem delay 20ms limit 100000
    tc -n snd qdisc add dev vs parent 1:1 handle 10: tbf rate 6mbit burst 15000 limit "$bloat_limit"
}
bloat_schedule() {
    sleep 10
    tc -n snd qdisc change dev vs parent 1:1 handle 10: tbf rate 2mbit burst 15000 limit "$bloat_limit"
    sleep 10
    tc -n snd qdisc change dev vs parent 1:1 handle 10: tbf rate 6mbit burst 15000 limit "$bloat_limit"
}

# Busy and total jiffies across every CPU, softirq included: kernel QUIC works in softirq.
cpu_sample() {
    awk '/^cpu / { busy = $2 + $3 + $4 + $7 + $8 + $9; print busy, busy + $5 + $6 }' /proc/stat
}

# Kernel QUIC's per-namespace counters (retransmits, drops), and the sender's veth counters, which
# give either stack's average packet size, around each case.
snmp() {
    for ns in snd rcv; do
        ip netns exec "$ns" cat /proc/net/quic/snmp >"$1/$ns-snmp-$2"
    done
    ip -n snd -s -j link show vs >"$1/snd-link-$2.json"
}

wait_listening() {
    for _ in $(seq 200); do
        if ip netns exec rcv ss -Hlun "sport = :$port" | grep -q .; then
            return 0
        fi
        sleep 0.05
    done
    echo "kq-matrix: nothing listening on :$port" >&2
    return 1
}

# run NAME PROFILE IMPL CC CLIENT_ARGS...
# A `profile-` case records every CPU with perf for its duration, once, in the first repetition:
# the sampling costs throughput, so those cases are kept out of the timed ones.
run() {
    local name=$1 profile=$2 impl=$3 cc=$4
    shift 4
    if ! [[ $name =~ $only ]]; then
        return 0
    fi

    if [[ $name == profile-* && $rep != 1 ]]; then
        return 0
    fi

    local bin dir=$results/$name/$rep schedule="" perf=""
    case $impl in
        kernel) bin=kquic ;;
        kuic) bin=$kuic ;;
    esac
    rm -rf "$dir"
    mkdir -p "$dir"
    echo "kq-matrix: $name" >&2

    clear_shaping
    case $profile in
        clean) ;;
        bloat) shape_bloat ;;
    esac

    ip netns exec rcv taskset -c 2 "$bin" server --listen "10.0.0.2:$port" \
        --cert "$work/cert.pem" --key "$work/key.pem" --cc "$cc" --out "$dir/server.csv" \
        2>"$dir/server.log" &
    local server=$!
    wait_listening

    snmp "$dir" before
    local before after
    before=$(cpu_sample)
    if [[ $profile == bloat ]]; then
        bloat_schedule &
        schedule=$!
    fi
    if [[ $name == profile-* ]]; then
        perf record -a -g -F 999 -o "$dir/perf.data" 2>"$dir/perf.log" &
        perf=$!
    fi
    local start end
    start=$(date +%s.%N)
    if ! timeout 120 ip netns exec snd taskset -c 1 "$bin" client --connect "10.0.0.2:$port" \
        --ca "$work/ca.pem" --cc "$cc" --out "$dir/client.csv" "$@" 2>"$dir/client.log"; then
        echo "kq-matrix: $name client failed:" >&2
        cat "$dir/client.log" >&2
        kill "$server" 2>/dev/null || true
        [[ -z $schedule ]] || kill "$schedule" 2>/dev/null || true
        [[ -z $perf ]] || kill -INT "$perf" 2>/dev/null || true
        return 1
    fi
    if [[ -n $perf ]]; then
        kill -INT "$perf"
        wait "$perf" || true
        # Self time by binary and symbol: kernel QUIC's work shows up under [quic] and the crypto code.
        perf report -i "$dir/perf.data" --stdio --no-children --percent-limit 0.5 --sort dso,sym \
            >"$dir/profile.txt" 2>/dev/null
        perf report -i "$dir/perf.data" --stdio --no-children --sort dso >"$dir/profile-dso.txt" 2>/dev/null
        rm "$dir/perf.data"
    fi
    if ! timeout 30 tail --pid="$server" -f /dev/null; then
        echo "kq-matrix: $name server did not exit" >&2
        kill "$server" 2>/dev/null || true
        return 1
    fi
    if ! wait "$server"; then
        echo "kq-matrix: $name server failed:" >&2
        cat "$dir/server.log" >&2
        return 1
    fi
    end=$(date +%s.%N)
    after=$(cpu_sample)
    snmp "$dir" after
    [[ -z $schedule ]] || wait "$schedule" 2>/dev/null || true

    read -r busy0 total0 <<<"$before"
    read -r busy1 total1 <<<"$after"
    cat >"$dir/meta.json" <<-EOF
		{"name": "$name", "rep": $rep, "profile": "$profile", "impl": "$impl", "cc": "$cc",
		 "args": "$*", "seconds": $(awk "BEGIN { print $end - $start }"),
		 "cpu_busy_jiffies": $((busy1 - busy0)), "cpu_total_jiffies": $((total1 - total0)),
		 "hz": $(getconf CLK_TCK), "cpus": $(nproc), "kernel": "$(uname -r)"}
	EOF
}

# lxin's perf_test: 256 MiB in 4 KiB writes (its maximum), Reno, the reference for kquic's bulk numbers.
reference() {
    local name=ref-$1-perf-test
    if ! [[ $name =~ $only ]]; then
        return 0
    fi
    local dir=$results/$name/$rep
    rm -rf "$dir"
    mkdir -p "$dir"
    echo "kq-matrix: $name" >&2
    clear_shaping
    ip netns exec rcv taskset -c 2 quic-perf-test --listen --addr 10.0.0.2 --port "$port" \
        --pkey "$work/key.pem" --cert "$work/cert.pem" >"$dir/server.log" 2>&1 &
    local server=$!
    wait_listening
    if ! timeout 120 ip netns exec snd taskset -c 1 quic-perf-test --addr 10.0.0.2 --port "$port" \
        --msg_len 4096 --tot_len 268435456 >"$dir/client.log" 2>&1; then
        echo "kq-matrix: $name failed:" >&2
        cat "$dir/client.log" >&2
        kill "$server"
        return 1
    fi
    # The server loops forever, accepting the next connection.
    kill "$server"
    wait "$server" 2>/dev/null || true
}

failed=0
bulk=(--duration 10 --bulk --frame-size 65536)
media=(--duration 30 --fps 30 --bitrate 4000000 --gop 30 --keyframe-ratio 8)
for rep in $(seq "$reps"); do
    for mtu in 1500 9000; do
        set_mtu "$mtu"
        reference "$mtu" || failed=1
        run "bulk-$mtu-kernel-reno" clean kernel reno "${bulk[@]}" || failed=1
        run "bulk-$mtu-kernel-cubic" clean kernel cubic "${bulk[@]}" || failed=1
        run "bulk-$mtu-kuic-cubic" clean kuic cubic "${bulk[@]}" || failed=1
        run "bulk-$mtu-kuic-bbr3" clean kuic bbr3 "${bulk[@]}" || failed=1
        run "profile-$mtu-kernel-cubic" clean kernel cubic "${bulk[@]}" || failed=1
        run "profile-$mtu-kuic-cubic" clean kuic cubic "${bulk[@]}" || failed=1
    done

    set_mtu 1500
    run media-kernel-cubic bloat kernel cubic "${media[@]}" --priority equal || failed=1
    run media-kernel-cubic-reset bloat kernel cubic "${media[@]}" --priority equal --reset-after 1500 || failed=1
    run media-kuic-cubic-equal bloat kuic cubic "${media[@]}" --priority equal || failed=1
    run media-kuic-cubic-newest bloat kuic cubic "${media[@]}" --priority newest || failed=1
    run media-kuic-cubic-newest-reset bloat kuic cubic "${media[@]}" --priority newest --reset-after 1500 || failed=1
    run media-kuic-bbr3-newest bloat kuic bbr3 "${media[@]}" --priority newest || failed=1
    run media-kuic-bbr3-newest-reset bloat kuic bbr3 "${media[@]}" --priority newest --reset-after 1500 || failed=1
done

clear_shaping
exit "$failed"
