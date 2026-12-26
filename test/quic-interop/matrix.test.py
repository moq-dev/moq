#!/usr/bin/env python3
"""The rebind check `prepare` patches into the pinned runner, on traces built by hand."""

import argparse
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import matrix

SERVER = "193.167.100.100"
OLD, NEW, NEWER = 1000, 2000, 3000


def setUpModule():
    """Patch the pinned runner exactly as run.sh does, and import its test cases."""
    temp = tempfile.TemporaryDirectory()
    unittest.addModuleCleanup(temp.cleanup)
    git = ["git", "-C", temp.name]
    subprocess.run(["git", "init", "--quiet", temp.name], check=True)
    url = "https://github.com/pylaterreur/quic-interop-runner.git"
    subprocess.run([*git, "fetch", "--quiet", "--depth", "1", url, matrix.load()["runner"]["commit"]], check=True)
    subprocess.run([*git, "checkout", "--quiet", "FETCH_HEAD"], check=True)
    matrix.prepare(argparse.Namespace(runner=temp.name, image="kuic", podman=False))

    # The runner's modules shadow the standard library's `trace`, and its own dependencies
    # only read pcaps and make files, which these tests replace.
    stubs = {name: mock.MagicMock() for name in ("pyshark", "Crypto", "Crypto.Cipher", "random_slugs")}
    modules = mock.patch.dict(sys.modules, stubs)
    modules.start()
    unittest.addModuleCleanup(modules.stop)
    sys.modules.pop("trace", None)
    path = mock.patch.object(sys, "path", [temp.name, *sys.path])
    path.start()
    unittest.addModuleCleanup(path.stop)
    global runner
    import testcases_quic as runner


class Packet(dict):
    """A server packet to `port`, or a client packet, carrying the given frames."""

    layers = ()

    def __init__(self, port=OLD, challenge=None, response=None):
        frames = {"path_challenge.data": challenge, "path_response.data": response}
        super().__init__(
            ip=SimpleNamespace(src=SERVER, dst="193.167.0.100"),
            udp=SimpleNamespace(srcport="443", dstport=str(port)),
            quic=SimpleNamespace(**{name: data for name, data in frames.items() if data is not None}),
        )


class Trace:
    def __init__(self, from_server, from_client=()):
        self.packets = {"FROM_SERVER": from_server, "FROM_CLIENT": from_client}

    def _get_direction_filter(self, direction):
        return direction.name

    def _get_packets(self, display_filter):
        return self.packets[display_filter.split()[0]]


class Rebind(unittest.TestCase):
    def check(self, sent, received, answered):
        """Judge a run whose server sent `sent`, and whose client received and answered these challenges."""
        case = runner.TestCasePortRebinding.__new__(runner.TestCasePortRebinding)
        case._keylog_file = lambda: "keys.log"
        case._server_trace = lambda: Trace(sent)
        case._client_trace = lambda: Trace(
            [Packet(challenge=data) for data in received], [Packet(response=data) for data in answered]
        )
        # The transfer's own check, which precedes this one, reads downloaded files.
        with mock.patch.object(runner.TestCaseTransfer, "check", return_value=runner.TestResult.SUCCEEDED):
            return case.check() == runner.TestResult.SUCCEEDED

    def test_an_answered_first_challenge_passes(self):
        self.assertTrue(self.check([Packet(), Packet(NEW, "a")], ["a"], ["a"]))

    def test_a_dropped_first_challenge_passes_once_a_later_one_is_answered(self):
        sent = [Packet(), Packet(NEW, "a"), Packet(NEW), Packet(NEW, "b")]
        self.assertTrue(self.check(sent, ["b"], ["b"]))

    def test_a_received_challenge_left_unanswered_fails(self):
        sent = [Packet(), Packet(NEW, "a"), Packet(NEW, "b")]
        self.assertFalse(self.check(sent, ["a", "b"], ["b"]))
        self.assertFalse(self.check(sent, ["b"], []))

    def test_a_path_with_no_answered_challenge_fails(self):
        sent = [Packet(), Packet(NEW, "a"), Packet(NEWER, "b")]
        self.assertTrue(self.check(sent, ["a", "b"], ["a", "b"]))
        self.assertFalse(self.check(sent, ["a"], ["a"]))
        self.assertFalse(self.check(sent, ["b"], ["b"]))

    def test_a_new_path_opened_without_a_challenge_fails(self):
        self.assertFalse(self.check([Packet(), Packet(NEW), Packet(NEW, "a")], ["a"], ["a"]))


if __name__ == "__main__":
    unittest.main()
