#!/usr/bin/env python3
"""What each `--scenarios` selection makes bench/browser/run.sh build, run and record, with stubbed tools."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

RUN = Path(__file__).resolve().parent / "browser/run.sh"
MICRO = ["frames", "drift", "ledger", "bandwidth", "replay", "resume-history", "buffered"]
HARNESS_TESTS = "bun test ./fixture.test.ts ./summary.test.ts ./consoles.browser.ts"

# Logs each call. Only builds are stubbed in cargo, which the harness needs to find its own xtask.
STUB = """#!/usr/bin/env bash
tool=$(basename "$0")
[[ $tool != cargo || $1 == build ]] || PATH=$REAL_PATH exec cargo "$@"
echo "$tool $*" >>"$CALLS"
[[ $tool != bun || $1 != micro.ts || $3 != "${FAIL_MICRO:-}" ]]
"""
# Becomes ready as moq-relay does, on the address run.sh passes to --listen.
RELAY = """#!/usr/bin/env python3
import os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

open(os.environ["CALLS"], "a").write("relay\\n")
host, port = sys.argv[sys.argv.index("--listen") + 1].split(":")
HTTPServer((host, int(port)), Handler).serve_forever()
"""


class Scenarios(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "bin").mkdir()
        for name, text in {"bin/bun": STUB, "bin/uv": STUB, "bin/cargo": STUB, "moq-relay": RELAY}.items():
            (self.root / name).write_text(text)
            (self.root / name).chmod(0o755)

    def bench(self, *args, **env):
        """run.sh's exit status, stderr and logged calls, less the dependency install."""
        calls = self.root / "calls"
        calls.write_text("")
        result = subprocess.run(
            [RUN, *args],
            env={
                **os.environ,
                "PATH": f"{self.root}/bin:{os.environ['PATH']}",
                "REAL_PATH": os.environ["PATH"],
                "CALLS": str(calls),
                "HARNESS_RUNS": str(self.root / "runs"),
                # Nothing here is measured, so never wait behind a real benchmark.
                "BENCH_LOCK_HELD": "1",
                "RELAY_BIN": str(self.root / "moq-relay"),
                **env,
            },
            capture_output=True,
            text=True,
        )
        return (
            result.returncode,
            result.stderr,
            [line for line in calls.read_text().splitlines() if not line.startswith("uv ")],
        )

    def flag(self, calls, name):
        """The value the one driver.ts call was given for a flag."""
        (driver,) = [call.split(" ") for call in calls if call.startswith("bun driver.ts ")]
        return driver[driver.index(name) + 1]

    def micro(self, calls):
        return [call.split(" ")[3] for call in calls if call.startswith("bun micro.ts --bench ")]

    def test_media_runs_and_records_only_media(self):
        # A failing frames ratio must not reach a run that never asked for it.
        status, stderr, calls = self.bench("--smoke", "--scenarios", "media", FAIL_MICRO="frames")
        self.assertEqual(status, 0, stderr)
        self.assertEqual(self.micro(calls), [])
        self.assertNotIn(HARNESS_TESTS, calls)
        self.assertIn("relay", calls)
        self.assertEqual(self.flag(calls, "--scenarios"), "media")
        self.assertEqual(self.flag(calls, "--micro"), "")

    def test_micro_needs_no_relay(self):
        status, stderr, calls = self.bench("--scenarios", "micro", RELAY_BIN="")
        self.assertEqual(status, 0, stderr)
        self.assertEqual(self.micro(calls), MICRO)
        # Nothing but the microbenchmarks: no relay build, page bundle, relay or driver.
        self.assertEqual(len(calls), len(MICRO), calls)

    def test_micro_beside_a_relay_scenario(self):
        status, stderr, calls = self.bench("--scenarios", "cmaf,micro,media")
        self.assertEqual(status, 0, stderr)
        self.assertNotIn(HARNESS_TESTS, calls)
        self.assertEqual(self.flag(calls, "--scenarios"), "cmaf,media")
        self.assertEqual(self.flag(calls, "--micro"), ",".join(MICRO))

    def test_no_selection_runs_everything(self):
        status, stderr, calls = self.bench("--smoke")
        self.assertEqual(status, 0, stderr)
        self.assertEqual(self.micro(calls), MICRO)
        self.assertIn(HARNESS_TESTS, calls)
        self.assertEqual(self.flag(calls, "--scenarios"), "transport,cmaf,media,racing,stats")
        self.assertEqual(self.flag(calls, "--micro"), ",".join(MICRO))

    def test_failing_frames_fails_every_run_that_selects_it(self):
        for args in ((), ("--smoke",), ("--scenarios", "micro"), ("--scenarios", "micro,media")):
            with self.subTest(args=args):
                status, _, calls = self.bench(*args, FAIL_MICRO="frames")
                self.assertNotEqual(status, 0)
                self.assertEqual(self.micro(calls), ["frames"])
                self.assertFalse([call for call in calls if call.startswith("bun driver.ts")])

    def test_bad_selection_fails_before_any_work(self):
        for args in (
            ("--scenarios",),
            ("--scenarios", ""),
            ("--scenarios", ","),
            ("--scenarios", "media,"),
            ("--scenarios", "frames"),
            ("--scenarios", "media,nope"),
            ("--scenarios", "cmaf media"),
            # These configure only the relay scenarios, so they would silently do nothing.
            ("HEAD", "--scenarios", "micro"),
            ("--rounds", "3", "--scenarios", "micro"),
        ):
            with self.subTest(args=args):
                status, stderr, calls = self.bench(*args)
                self.assertEqual(status, 2, stderr)
                self.assertIn("error: ", stderr)
                self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
