"""Run a command against a private PulseAudio server with one null sink, `moq-null`.

    python3 pulse.py --dir <run dir> -- <command> [args...]

The server's configuration and log live under --dir; its socket lives in a short
temporary directory removed on exit, so --dir may be arbitrarily deep. Only the
command's process tree sees them: the desktop sound server and its settings are
untouched, and no physical device is opened. ALSA's default PCM routes to the
server, so the production ALSA/cpal backend plays into the null sink, which
clocks it in real time. SIGINT and SIGTERM go to the command, and this exits
with its status.
"""

import argparse
import os
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


def run():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dir", required=True, type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("no command to run")

    root = args.dir
    config_home = root / "config"
    config_home.mkdir(mode=0o700, parents=True)
    # A Unix socket path must fit sockaddr_un's 108 bytes, which a run directory under a deep
    # checkout already exceeds, so the runtime directory comes from the temp root instead.
    runtime = Path(tempfile.mkdtemp(prefix="moq-pulse-"))
    # Harnesses SIGKILL a failed row's process group, which skips any `finally`, so a helper in
    # its own session removes the directory once our end of its pipe closes, however we exit.
    reaper = subprocess.Popen(
        [sys.executable, "-c", "import shutil, sys; sys.stdin.read(); shutil.rmtree(sys.argv[1])", str(runtime)],
        stdin=subprocess.PIPE,
        start_new_session=True,
    )
    try:
        return serve(parser, root, config_home, runtime, command)
    finally:
        reaper.stdin.close()
        if reaper.wait() != 0:
            raise RuntimeError(f"could not remove {runtime}")


def serve(parser, root, config_home, runtime, command):
    socket = runtime / "s"
    if len(os.fsencode(socket)) >= 108:
        parser.error(f"socket path {socket} is too long for a Unix socket; use a shorter TMPDIR")
    config = root / "alsa.conf"
    config.write_text(f'pcm.!default {{ type pulse server "unix:{socket}" }}\n')
    env = os.environ | {
        "XDG_RUNTIME_DIR": str(runtime),
        "XDG_CONFIG_HOME": str(config_home),
        "PULSE_COOKIE": str(runtime / "cookie"),
        "PULSE_RUNTIME_PATH": str(runtime),
        "PULSE_SERVER": f"unix:{socket}",
        "ALSA_CONFIG_PATH": str(config),
        "DISPLAY": "",
        "WAYLAND_DISPLAY": "",
    }
    # The daemon claims org.PulseAudio1 even without a D-Bus module. With no
    # session address (and no DISPLAY to autolaunch one), it uses only our socket.
    # Keep the wrapped command's session bus available for its other services.
    daemon_env = env.copy()
    daemon_env.pop("DBUS_SESSION_BUS_ADDRESS", None)

    # By default the null sink renders 2 s ahead and sleeps through it, and a new stream does not
    # rewind that, so a stream's first callback waits up to 2 s: Firefox reports its AudioContext
    # suspended until then. `norewinds` caps the block at 50 ms, which starts streams in tens of
    # milliseconds, as a real device does.
    pulse = subprocess.Popen(
        [
            "pulseaudio",
            "--daemonize=no",
            "--use-pid-file=no",
            "--exit-idle-time=-1",
            "--log-level=info",
            "--log-target=stderr",
            "-n",
            f"--load=module-native-protocol-unix socket={socket} auth-anonymous=1",
            "--load=module-null-sink sink_name=moq-null rate=48000 channels=2 norewinds=1",
        ],
        env=daemon_env,
        stderr=subprocess.PIPE,
    )
    try:
        assert pulse.stderr is not None
        log = (root / "pulse.log").open("wb")
        with selectors.DefaultSelector() as ready:
            ready.register(pulse.stderr, selectors.EVENT_READ)
            deadline = time.monotonic() + 30
            pending = b""
            while b"Daemon startup complete" not in pending:
                if not ready.select(max(0, deadline - time.monotonic())):
                    raise RuntimeError("private audio server did not start")
                chunk = os.read(pulse.stderr.fileno(), 65536)
                if not chunk:
                    raise RuntimeError("private audio server exited during startup")
                log.write(chunk)
                pending = (pending + chunk)[-65536:]
        # The rest of its log is drained into the file, so a full pipe never stalls it.
        forward = threading.Thread(target=shutil.copyfileobj, args=(pulse.stderr, log), daemon=True)
        forward.start()
        child = subprocess.Popen(command, env=env)
        # Ctrl-C and termination are the command's to handle, such as a player writing its last
        # metrics sample, so the server outlives it and the command's status stands.
        for signum in (signal.SIGINT, signal.SIGTERM):
            signal.signal(signum, lambda signum, _frame: child.send_signal(signum))
        try:
            return child.wait()
        finally:
            pulse.terminate()
            try:
                pulse.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass  # the outer finally kills it; the command's status stands
            forward.join(timeout=5)
    finally:
        if pulse.poll() is None:
            pulse.kill()
            pulse.wait()


if __name__ == "__main__":
    sys.exit(run())
