"""Scheduled gates and the cache shared by nightly counts and bisects."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"


def workflow(name):
    return yaml.load((WORKFLOWS / name).read_text(), Loader=yaml.BaseLoader)


class ScheduleTest(unittest.TestCase):
    def test_weekly_signal_precedes_release(self):
        def hour(name):
            cron = workflow(name)["on"]["schedule"][0]["cron"]
            minute, hour, day, month, weekday = cron.split()
            self.assertEqual((day, month), ("*", "*"))
            return (int(weekday) % 7 * 24 + int(hour)) * 60 + int(minute)

        # Give the signal lanes a day's lead over the Saturday release gate.
        self.assertEqual((hour("weekly-release.yml") - hour("weekly.yml")) % (7 * 24 * 60), 24 * 60)

    def test_bisect_can_restore_the_previous_weeks_dependencies(self):
        steps = workflow("instructions.yml")["jobs"]["instructions"]["steps"]
        key = next(step for step in steps if step.get("id") == "key")
        restore = next(step for step in steps if step.get("id") == "dependencies")["with"]
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            subprocess.run(
                ["bash", "-ec", "nix() { echo compiler; }\ndate() { echo 2027-W01; }\n" + key["run"]],
                env=dict(os.environ, GITHUB_OUTPUT=str(output), RUNNER_OS="Linux", RUNNER_ARCH="X64"),
                check=True,
            )
            values = dict(line.split("=", 1) for line in output.read_text().splitlines())

        def resolved(field):
            return values[restore[field].removeprefix("${{ steps.key.outputs.").removesuffix(" }}")]

        self.assertEqual(resolved("key"), "instructions-v1-Linux-X64-compiler-2027-W01")
        self.assertEqual(resolved("restore-keys"), "instructions-v1-Linux-X64-compiler-")


if __name__ == "__main__":
    unittest.main()
