#!/usr/bin/env python3
"""Prove scoped upstream selection and failure sensitivity without a network."""

import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from prepare import prepare

UPSTREAM = Path(sys.argv.pop(1)).read_text()
SECTIONS = re.search(r'^SECTIONS="([^"]+)"$', Path(__file__).with_name("run.sh").read_text(), re.MULTILINE)[1]


class Selection(unittest.TestCase):
    def run_suite(self, exit_code=0):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = root / "conformance.sh"
            script.write_text(prepare(UPSTREAM))
            client = root / "moxygen/moqtest/moqtest_client"
            client.parent.mkdir(parents=True)
            client.write_text("""#!/usr/bin/env python3
import json, os, sys
with open(os.environ["CONFORMANCE_CALLS"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
print("MoQTest verification result: SUCCESS")
sys.exit(int(os.environ["CONFORMANCE_EXIT"]))
""")
            client.chmod(0o755)
            calls = root / "calls.jsonl"
            env = dict(
                os.environ,
                SECTIONS=SECTIONS,
                MOXYGEN_DIR=str(root),
                CONFORMANCE_CALLS=str(calls),
                CONFORMANCE_EXIT=str(exit_code),
            )
            result = subprocess.run(
                ["bash", str(script), "http://127.0.0.1:1", "16", "Q"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            return result, [json.loads(line) for line in calls.read_text().splitlines()]

    def test_every_selected_case_uses_supported_forwarding(self):
        result, calls = self.run_suite()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for call in calls:
            preference = next(arg for arg in call if arg.startswith("--forwarding_preference="))
            self.assertEqual(preference, "--forwarding_preference=0")
        subscribes = [call for call in calls if "--request=subscribe" in call]
        self.assertEqual(len(subscribes), 24)
        print(f"selected {len(calls)} upstream cases")

    def test_the_selected_fetches_are_exact(self):
        _, calls = self.run_suite()
        ranges = [
            tuple(arg.split("=")[1] for arg in call if arg.startswith(("--start_location=", "--end_location=")))
            for call in calls
            if "--request=fetch" in call
        ]
        # Range C, B-C and C-D, on a track without end of group markers and one with them.
        self.assertEqual(
            ranges,
            [("2,0", "2,10"), ("1,0", "2,10"), ("2,0", "3,10"), ("2,0", "2,11"), ("1,0", "2,11"), ("2,0", "3,11")],
        )

    def test_the_excluded_fetches_are_exact(self):
        result, _ = self.run_suite()
        excluded = re.findall(r"^EXCLUDED \((.+?)\): (FETCH .+)$", result.stdout, re.MULTILINE)
        self.assertEqual(
            excluded,
            [
                ("FETCH through the live edge", "FETCH with ONE_SUBGROUP_PER_GROUP"),
                ("nonzero subgroup", "FETCH with ONE_SUBGROUP_PER_OBJECT"),
                ("nonzero subgroup", "FETCH with TWO_SUBGROUPS_PER_GROUP"),
                ("datagram delivery", "FETCH with DATAGRAM"),
                ("FETCH through the live edge", "FETCH specific range"),
                ("nonzero subgroup", "FETCH single object"),
                ("FETCH through the live edge", "FETCH with large objects"),
                ("FETCH through the live edge", "FETCH with end of group markers"),
                ("FETCH through the live edge", "FETCH with extensions"),
                ("FETCH through the live edge", "FETCH range A-E, B-D cached"),
                ("FETCH through the live edge", "FETCH range A-E cached, end of group markers"),
            ],
        )

    def test_a_client_crash_after_success_still_fails_the_suite(self):
        result, calls = self.run_suite(5)
        self.assertTrue(calls)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Client exited with status 5", result.stdout)

    def test_an_upstream_selection_change_is_refused(self):
        with self.assertRaises(ValueError):
            prepare(UPSTREAM.replace("local args=", "local renamed="))

    def test_a_renamed_excluded_fetch_is_refused(self):
        with self.assertRaises(ValueError):
            prepare(UPSTREAM.replace("FETCH specific range", "FETCH one range"))


if __name__ == "__main__":
    unittest.main()
