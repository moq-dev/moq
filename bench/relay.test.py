#!/usr/bin/env python3
"""Exercise relay workload lifetimes with deterministic fake counters."""

import contextlib
import errno
import os
import random
import signal
import socket
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class Loss(unittest.TestCase):
    def test_loss_is_lifetime_lost_over_expected(self):
        import json

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stats, summary = root / "stats.jsonl", root / "summary.json"
            rows = [
                dict(
                    timestamp_ms=t,
                    bytes_sent=t,
                    bytes_recv=t,
                    frames_sent=t,
                    frames_recv=t,
                    groups_expected=t // 60,
                    groups_lost=lost,
                    latency_p50_ms=1,
                    latency_p99_ms=2,
                )
                for t, lost in [(600, 1), (1200, 2), (6000, 3)]
            ]
            stats.write_text("".join(json.dumps(row) + "\n" for row in rows))
            result = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1/bench/relay.sh"; summarize_load "$2" "$3" fixture',
                    "test",
                    str(ROOT),
                    str(stats),
                    str(summary),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            report = json.loads(summary.read_text())
            self.assertEqual(report["loss_pct"], 3)
            self.assertEqual(report["ramp"], dict(groups_lost=2, groups_expected=20, loss_pct=10))
            self.assertEqual(report["steady"], dict(groups_lost=1, groups_expected=80, loss_pct=1.25))


class Dial(unittest.TestCase):
    def dial(self, transport):
        result = subprocess.run(
            [
                "bash",
                "-c",
                'source "$1/bench/relay.sh"; TRANSPORT=$2; relay_dial 4500',
                "test",
                str(ROOT),
                transport,
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        url, *flags = result.stdout.splitlines()
        return url, flags

    def test_every_transport_dials_the_bound_address_without_resolving(self):
        insecure, no_fallback = "--connect-tls-insecure", "--connect-websocket-enabled=false"
        expected = {
            "quic": ("https://127.0.0.1:4500", [insecure, no_fallback]),
            "ws": ("ws://127.0.0.1:4500", []),
            "wss": ("wss://127.0.0.1:4502", [insecure]),
            "tcp": ("tcp://127.0.0.1:4502", []),
            "tls": ("tls://127.0.0.1:4502", [insecure]),
        }
        for transport, dial in expected.items():
            with self.subTest(transport=transport):
                self.assertEqual(self.dial(transport), dial)

    def test_unknown_transport_is_refused(self):
        result = subprocess.run(
            ["bash", "-c", 'source "$1/bench/relay.sh"; TRANSPORT=udp; relay_dial 4500', "test", str(ROOT)],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unknown relay transport", result.stderr)


class Runtime(unittest.TestCase):
    def config(self, runtime):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "relay.toml"
            script = 'source "$1/bench/relay.sh"; RUN=$2 relay_config "$3" 4500 "$4" 8'
            command = ["bash", "-euc", script, "test", str(ROOT), directory, str(path), runtime]
            subprocess.run(command, check=True)
            return tomllib.loads(path.read_text()).get("runtime")

    def test_each_runtime_is_explicit_so_a_new_default_moves_no_row(self):
        self.assertIsNone(self.config(""))
        self.assertEqual(self.config("tokio-shared"), {"workers": "shared"})
        self.assertEqual(self.config("tokio-workers"), {"workers": 8, "pin": False})
        self.assertEqual(self.config("io-uring-workers"), {"workers": 8, "pin": False, "io_uring": True})


class Lifecycle(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "linux", "relay process metrics require Linux")
    def test_sampler_stops_generator_after_collecting_both_processes(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            os.mkfifo(run / "ready")
            fake = run / "process.py"
            fake.write_text("""#!/usr/bin/env python3
import argparse, json, os, pathlib, signal, sys
p = argparse.ArgumentParser()
p.add_argument('--pid', action='append', type=int, default=[])
p.add_argument('--output', type=pathlib.Path, required=True)
a, rest = p.parse_known_args()
if not a.pid:
    assert '--duration' not in rest
    assert rest[rest.index('--connect') + 1] == 'https://127.0.0.1:4500'
    assert '--connect-websocket-enabled=false' in rest
    signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
    a.output.write_text(''.join(json.dumps(dict(timestamp_ms=t, bytes_sent=t*10, bytes_recv=t*10,
        frames_sent=t, frames_recv=t, groups_expected=1, groups_lost=0,
        latency_p50_ms=1, latency_p99_ms=1))+'\\n' for t in range(500,10000,500)))
    with open(os.environ['READY'], 'w') as ready:
        ready.write('ready')
    while True: signal.pause()
else:
    assert rest[0] == 'host' and '--threads' in rest
    with open(os.environ['READY']) as ready: assert ready.read() == 'ready'
    a.output.write_text(''.join(json.dumps(dict(timestamp_ms=t, pid=pid, cpu_user=t/1000,
        cpu_system=0, ctx_voluntary=t, ctx_involuntary=0, rss_bytes=1, threads=1,
        per_thread=[]))+'\\n' for t in range(0,10500,500) for pid in a.pid))
""")
            fake.chmod(0o755)
            script = """set -euo pipefail
ROOT=$1 RUN=$2 LOAD_BIN=$3 HOST_CMD=("$3" host)
RELAY_PID= HOST_PID= LOAD_PID=
trap 'for pid in "$LOAD_PID" "$HOST_PID"; do if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi; done' EXIT
source "$ROOT/bench/relay.sh"
start_relay() { RELAY_PID=$$; RELAY_PORT=4500; }
stop_relay() { RELAY_PID=; }
run_workload fixture ignored video
"""  # noqa: E501
            result = subprocess.run(
                ["bash", "-c", script, "test", str(ROOT), str(run), str(fake)],
                env=dict(os.environ, READY=str(run / "ready")),
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            import json

            result = json.loads((run / "relay/fixture/video/summary.json").read_text())
            self.assertEqual(result["cpu_cores"], 1)
            self.assertEqual(result["generator"]["cpu_cores"], 1)
            self.assertEqual(result["host_window_start_ms"], result["throughput_window_start_ms"])
            self.assertEqual(
                result["dial"],
                dict(host="127.0.0.1", flags=["--connect-tls-insecure", "--connect-websocket-enabled=false"]),
            )

    def test_generator_duration_limits_workload_without_sampler(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            fake = run / "load.py"
            fake.write_text("""#!/usr/bin/env python3
import argparse, json, pathlib
p = argparse.ArgumentParser()
p.add_argument('--duration', required=True)
p.add_argument('--output', type=pathlib.Path, required=True)
a, _ = p.parse_known_args()
assert a.duration == '10s'
a.output.write_text(''.join(json.dumps(dict(timestamp_ms=t, bytes_sent=t*10, bytes_recv=t*10,
    frames_sent=t, frames_recv=t, groups_expected=1, groups_lost=0,
    latency_p50_ms=1, latency_p99_ms=1))+'\\n' for t in (0, 5000, 10000)))
""")
            fake.chmod(0o755)
            script = """set -euo pipefail
ROOT=$1 RUN=$2 LOAD_BIN=$3 HOST_CMD=(false)
source "$ROOT/bench/relay.sh"
# Exercise the non-Linux branch on Linux CI too.
uname() { printf 'Darwin\\n'; }
start_relay() { RELAY_PID=$$; RELAY_PORT=4500; }
stop_relay() { RELAY_PID=; }
run_workload fixture ignored video
"""
            result = subprocess.run(
                ["bash", "-c", script, "test", str(ROOT), str(run), str(fake)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            import json

            report = json.loads((run / "relay/fixture/video/summary.json").read_text())
            self.assertEqual(report["throughput_window_start_ms"], 5000)
            self.assertEqual(report["throughput_window_end_ms"], 10000)
            self.assertEqual(report["recv_fps"], 1000)
            self.assertNotIn("cpu_cores", report)
            self.assertNotIn("generator", report)
            self.assertEqual(report["dial"]["host"], "127.0.0.1")


def bind_tcp_and_udp_on_one_port(sockets):
    """Return a port that a TCP listener and a UDP socket both hold, keeping them in `sockets`.

    TCP and UDP have separate port spaces, so a number the OS picks for one says nothing
    about the other. Each refused TCP draw keeps its UDP socket open, so the next draw is
    a new number and the search ends once a pair binds.
    """
    while True:
        udp = sockets.enter_context(socket.socket(type=socket.SOCK_DGRAM))
        udp.bind(("127.0.0.1", 0))
        port = udp.getsockname()[1]
        tcp = socket.socket()
        try:
            tcp.bind(("127.0.0.1", port))
        except OSError as error:
            tcp.close()
            if error.errno != errno.EADDRINUSE:
                raise
            continue
        sockets.enter_context(tcp)
        tcp.listen()
        return port


@unittest.skipUnless(sys.platform == "linux", "relay process metrics require Linux")
class PortOwnership(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.xtask = os.environ.get("BENCH_XTASK") or subprocess.check_output([ROOT / "sh/xtask"], text=True).strip()

    def run_shell(self, script, directory, relay, **env):
        process = subprocess.Popen(
            ["bash", "-c", script, "test", str(ROOT), str(directory), str(relay)],
            env=dict(os.environ, BENCH_XTASK=self.xtask, **env),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            stdout, stderr = process.communicate(timeout=15)
            return subprocess.CompletedProcess(process.args, process.returncode, stdout, stderr)
        finally:
            if process.poll() is None:
                # This session contains only the fixture shell and its own children.
                os.killpg(process.pid, signal.SIGTERM)
                process.wait()

    def test_a_foreign_listener_never_proves_relay_readiness(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            holder = run / "hold.py"
            holder.write_text("""#!/usr/bin/env python3
import signal, socket, sys
prefix, port = sys.argv[1], int(sys.argv[2])
try:
    tcp = socket.socket()
    tcp.bind(('127.0.0.1', port))
    tcp.listen()
    udp = socket.socket(type=socket.SOCK_DGRAM)
    udp.bind(('127.0.0.1', port))
except OSError as error:
    # Another owner already holds the port, which is just as foreign: report it and release the relay.
    with open(prefix + '.ready', 'w') as ready: ready.write(f'busy: {error}\\n')
    with open(prefix + '.release', 'w') as release: release.write('release\\n')
    sys.exit()
with open(prefix + '.ready', 'w') as ready: ready.write('ready\\n')
connection, _ = tcp.accept()
connection.close()
with open(prefix + '.release', 'w') as release: release.write('release\\n')
while True: signal.pause()
""")
            relay = run / "relay.py"
            relay.write_text("""#!/usr/bin/env python3
import sys
# Stay alive until the harness probes the foreign listener, making the race deterministic.
with open(sys.argv[1] + '.release') as release: release.read()
sys.exit('Address already in use: fixture collision')
""")
            relay.chmod(0o755)
            script = """set -euo pipefail
ROOT=$1 RUN=$2 RELAY_PID=
HOLDERS=()
trap 'for pid in "${HOLDERS[@]}" "$RELAY_PID"; do if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi; done' EXIT
source "$ROOT/bench/relay.sh"
RANDOM=$SEED
relay_config() {
    : > "$1"
    mkfifo "$1.ready" "$1.release"
    python3 "$RUN/hold.py" "$1" "$2" &
    HOLDERS+=("$!")
    IFS= read -r ready < "$1.ready"
    printf '%s\\n' "$ready" >> "$RUN/holds"
    # Reseeding redraws this port, so once a holder owns one every later attempt collides with it.
    [[ $ready == ready ]] || SEED=$((SEED + 1))
    RANDOM=$SEED
}
start_relay "$3" "$RUN"
"""  # noqa: E501
            result = self.run_shell(script, run, relay, SEED=str(random.randrange(32768)))
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("relay failed to start", result.stderr)
            self.assertIn("Address already in use: fixture collision", result.stderr)
            holds = (run / "holds").read_text().splitlines()
            self.assertIn("ready", holds)
            self.assertTrue(any(hold.startswith("busy") for hold in holds), holds)

    def test_startup_requires_tcp_and_udp_owned_by_the_relay(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            relay = run / "relay.py"
            relay.write_text("""#!/usr/bin/env python3
import signal, socket, sys, tomllib
config = tomllib.loads(open(sys.argv[1]).read())
port = int(config['listen']['bind'].rsplit(':', 1)[1])
tcp = socket.socket()
tcp.bind(('127.0.0.1', port))
tcp.listen()
udp = socket.socket(type=socket.SOCK_DGRAM)
udp.bind(('127.0.0.1', port))
while True: signal.pause()
""")
            relay.chmod(0o755)
            script = """set -euo pipefail
ROOT=$1 RUN=$2 RELAY_PID=
trap 'if [[ -n $RELAY_PID ]]; then kill "$RELAY_PID" 2>/dev/null || true; wait "$RELAY_PID" 2>/dev/null || true; fi' EXIT
source "$ROOT/bench/relay.sh"
start_relay "$3" "$RUN"
relay_owns_port "$RELAY_PID" "$RELAY_PORT"
stop_relay
"""  # noqa: E501
            result = self.run_shell(script, run, relay)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_tcp_without_udp_is_not_owned_as_a_relay_port(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket() as tcp:
            tcp.bind(("127.0.0.1", 0))
            tcp.listen()
            script = """set -euo pipefail
ROOT=$1 RUN=$2
source "$ROOT/bench/relay.sh"
relay_owns_port "$OWNER_PID" "$PORT"
"""
            result = self.run_shell(
                script, Path(directory), "unused", OWNER_PID=str(os.getpid()), PORT=str(tcp.getsockname()[1])
            )
            self.assertEqual(result.returncode, 1, result.stderr)

    def test_a_stream_transport_needs_its_own_listener(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as sockets:
            port = bind_tcp_and_udp_on_one_port(sockets)
            script = """set -euo pipefail
ROOT=$1 RUN=$2
source "$ROOT/bench/relay.sh"
TRANSPORT=ws relay_owns_port "$OWNER_PID" "$PORT"
! TRANSPORT=tls relay_owns_port "$OWNER_PID" "$PORT"
"""
            result = self.run_shell(script, Path(directory), "unused", OWNER_PID=str(os.getpid()), PORT=str(port))
            self.assertEqual(result.returncode, 0, result.stderr)


unittest.main()
