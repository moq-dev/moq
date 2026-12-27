"""Run a command against a private PipeWire daemon and WirePlumber session manager.

    python3 pipewire.py --dir <run dir> -- <command> [args...]

The daemon, the session manager, their sockets, configuration, and state live
under --dir, and only the command's process tree sees them: the desktop's
PipeWire, its devices, and its saved settings are untouched. The graph holds
one null sink, `moq-null`, which the session manager makes the default output
and which clocks the graph in real time, and no hardware, so nothing reaches a
speaker. The same daemon serves Pulse clients on a private Unix socket.
SIGINT and SIGTERM go to the command, and this exits with its status, or dies
of the signal that ended it. One that arrives before the command starts stops
the daemons and ends this the same way.
"""

import argparse
import os
import selectors
import signal
import subprocess
import sys
import time
from pathlib import Path

SIGNALS = (signal.SIGINT, signal.SIGTERM)


class Interrupted(Exception):
    """A signal arrived before the command started."""

    def __init__(self, signum):
        super().__init__(signum)
        self.signum = signum


CONFIG = """
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    support.dbus = false
    default.clock.rate = 48000
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-access }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-protocol-pulse args = { server.address = [ "unix:moq-pulse" ] } }
]
context.objects = [
    { factory = adapter
        args = {
            factory.name = support.null-audio-sink
            node.name = moq-null
            node.description = "moq null sink"
            media.class = Audio/Sink
            audio.position = [ FL FR ]
            priority.session = 1000
            priority.driver = 1000
        }
    }
]
"""

# The policy alone: no hardware monitors, no D-Bus services, and no saved state.
SESSION = """
wireplumber.profiles = {
    moq-test = {
        inherits = [ policy, mixin.systemwide-session, mixin.stateless ]
        support.dbus = disabled
    }
}
"""


def run():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dir", required=True, type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("no command to run")

    root = args.dir.absolute()
    # One-letter names: a Unix socket path must fit sockaddr_un's 108 bytes.
    runtime = root / "r"
    socket = runtime / "pipewire-0"
    if len(os.fsencode(socket)) >= 108:
        parser.error(f"socket path {socket} is too long for a Unix socket; use a shorter --dir")
    runtime.mkdir(mode=0o700, parents=True)
    config = root / "pipewire.conf"
    config.write_text(CONFIG)
    session = root / "config" / "wireplumber" / "wireplumber.conf.d"
    session.mkdir(mode=0o700, parents=True)
    (session / "moq-test.conf").write_text(SESSION)
    env = os.environ | {
        "PIPEWIRE_RUNTIME_DIR": str(runtime),
        "PIPEWIRE_REMOTE": "pipewire-0",
        "PULSE_RUNTIME_PATH": str(runtime),
        "PULSE_SERVER": f"unix:{runtime}/moq-pulse",
        "PULSE_COOKIE": str(runtime / "cookie"),
    }
    # The session manager reads its drop-in from here and keeps state here, and
    # with no session bus it reaches no desktop service.
    manager_env = env | {
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_RUNTIME_DIR": str(runtime),
        "DISPLAY": "",
    }
    manager_env.pop("DBUS_SESSION_BUS_ADDRESS", None)

    daemon = manager = child = None
    # Signals that arrive while the command is being started, sent to it after.
    held = None

    def forward(signum, _frame):
        if child is not None:
            child.send_signal(signum)
        elif held is not None:
            held.append(signum)
        else:
            raise Interrupted(signum)

    for signum in SIGNALS:
        signal.signal(signum, forward)
    try:
        log = (root / "pipewire.log").open("wb")
        daemon = subprocess.Popen(["pipewire", "-c", str(config)], env=env, stdout=log, stderr=log)
        # The daemon has no readiness signal, so wait for its socket.
        deadline = time.monotonic() + 30
        while not socket.exists():
            if daemon.poll() is not None:
                raise RuntimeError(f"private PipeWire daemon exited during startup; see {root / 'pipewire.log'}")
            if time.monotonic() > deadline:
                raise RuntimeError("private PipeWire daemon did not start")
            with selectors.DefaultSelector() as idle:
                idle.select(0.05)
        manager_log = (root / "wireplumber.log").open("wb")
        manager = subprocess.Popen(
            ["wireplumber", "--profile", "moq-test"], env=manager_env, stdout=manager_log, stderr=manager_log
        )
        # The null sink becomes the default output once the policy has run.
        deadline = time.monotonic() + 30
        while not default_sink(env, deadline):
            if manager.poll() is not None:
                raise RuntimeError(f"WirePlumber exited during startup; see {root / 'wireplumber.log'}")
            if time.monotonic() > deadline:
                raise RuntimeError("WirePlumber did not choose the null sink as the default output")
            with selectors.DefaultSelector() as idle:
                idle.select(0.05)
        held = []
        child = subprocess.Popen(command, env=env)
        for signum in held:
            child.send_signal(signum)
        return child.wait()
    finally:
        # The command has ended or never started; nothing may cut cleanup short.
        for signum in SIGNALS:
            signal.signal(signum, signal.SIG_IGN)
        for process in (manager, daemon):
            if process is None:
                continue
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def default_sink(env, deadline):
    """Whether the session manager has made `moq-null` the default output. A
    daemon that stops answering counts as not yet, so the deadline still ends
    startup."""
    try:
        result = subprocess.run(
            ["pw-metadata", "0", "default.audio.sink"],
            env=env,
            capture_output=True,
            text=True,
            timeout=max(deadline - time.monotonic(), 0.1),
        )
    except subprocess.TimeoutExpired:
        return False
    return "moq-null" in result.stdout


def main():
    try:
        status = run()
    except Interrupted as interrupted:
        status = -interrupted.signum
    if status < 0:
        # Die of the same signal, as the caller would see the command do.
        if -status != signal.SIGKILL:
            signal.signal(-status, signal.SIG_DFL)
        os.kill(os.getpid(), -status)
    sys.exit(status)


if __name__ == "__main__":
    main()
