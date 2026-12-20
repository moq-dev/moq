"""Private audio servers start together and play on their own sinks under one session bus."""

import array
import json
import math
import os
import signal
import string
import subprocess
import sys
import tempfile
import unittest
import wave
from contextlib import ExitStack
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Bytes a D-Bus address value may carry unescaped; the rest are %-encoded, including XML's `&` and `<`.
DBUS_SAFE = frozenset((string.ascii_letters + string.digits + "-_/.\\*").encode())


def dbus_unix_path(path):
    return "unix:path=" + "".join(chr(b) if b in DBUS_SAFE else f"%{b:02x}" for b in os.fsencode(path))


def play(tone):
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"]
    info = json.loads(subprocess.check_output(["pactl", "--format=json", "info"]))
    assert info["server_string"] == os.environ["PULSE_SERVER"]
    assert info["default_sink_name"] == "moq-null"
    # Hold both daemons alive before either playback can finish and release its D-Bus name.
    print("ready", flush=True)
    assert sys.stdin.readline() == "play\n"
    subprocess.run(["paplay", "--device=moq-null", str(tone)], check=True)


def parallel(root):
    # A run directory deeper than a Unix socket path may be, as under a T3 worktree.
    runs_root = root / ("deep-" * 20)
    assert len(os.fsencode(runs_root / "one")) >= 108
    with ExitStack() as children:
        runs = [
            children.enter_context(
                subprocess.Popen(
                    [
                        sys.executable,
                        str(HERE / "pulse.py"),
                        "--dir",
                        str(runs_root / name),
                        "--",
                        sys.executable,
                        str(Path(__file__).resolve()),
                        "--play",
                        str(root / "tone.wav"),
                    ],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    # Short and private, so the test can check each server removes its socket directory.
                    env=os.environ | {"TMPDIR": str(root / "t")},
                )
            )
            for name in ("one", "two")
        ]
        for child in runs:
            line = child.stdout.readline()
            if line != b"ready\n":
                # Surface why, such as a startup rejection or a failed pactl check, not only that it failed.
                output, _ = child.communicate()
                raise AssertionError("private server exited before playback:\n" + (line + output).decode())
        for child in runs:
            child.stdin.write(b"play\n")
            child.stdin.flush()
        for child in runs:
            output, _ = child.communicate()
            assert child.returncode == 0, output.decode()
    leftover = list((root / "t").iterdir())
    assert not leftover, f"private servers left runtime directories behind: {leftover}"


@unittest.skipUnless(sys.platform == "linux", "private PulseAudio is Linux-only")
class Pulse(unittest.TestCase):
    def test_parallel_playback(self):
        # The system temp dir keeps the bus socket inside sockaddr_un's 108 bytes, however deep the checkout.
        with tempfile.TemporaryDirectory(prefix="pulse-") as directory:
            root = Path(directory)
            (root / "t").mkdir()
            bus_config = root / "bus.conf"
            bus_config.write_text(
                f"<busconfig><type>session</type><listen>{dbus_unix_path(root / 'b')}</listen><auth>EXTERNAL</auth>"
                '<policy context="default"><allow own="*"/><allow send_destination="*"/>'
                '<allow receive_sender="*"/></policy></busconfig>'
            )
            with wave.open(str(root / "tone.wav"), "wb") as tone:
                tone.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
                samples = array.array("h", (int(8000 * math.sin(2 * math.pi * 440 * i / 48000)) for i in range(12000)))
                if sys.byteorder != "little":
                    samples.byteswap()
                tone.writeframes(samples.tobytes())
            # The shared bus is private to this test, never the desktop's session bus.
            with subprocess.Popen(
                [
                    "dbus-run-session",
                    f"--config-file={bus_config}",
                    "--",
                    sys.executable,
                    str(Path(__file__).resolve()),
                    "--parallel",
                    str(root),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            ) as session:
                timed_out = False
                try:
                    # Each pulse.py may spend 30 s on startup alone; leave room for playback after it.
                    session.communicate(timeout=60)
                except subprocess.TimeoutExpired:
                    timed_out = True
                finally:
                    # Reap the whole test tree even if startup or a playback client hangs.
                    try:
                        os.killpg(session.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    output, _ = session.communicate()
            logs = "\n".join(f"{log}:\n{log.read_text()}" for log in root.glob("*/*/pulse.log"))
            diagnostics = output.decode() + logs
            self.assertFalse(timed_out, "private audio test timed out\n" + diagnostics)
            self.assertEqual(session.returncode, 0, diagnostics)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--play"]:
        play(Path(sys.argv[2]))
    elif sys.argv[1:2] == ["--parallel"]:
        parallel(Path(sys.argv[2]))
    else:
        unittest.main()
