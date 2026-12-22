#!/usr/bin/env python3
"""Every TLA+ config runs, and must pass, break its rule, or fail its negative control as it declares."""

import os
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# `just <lang> tla <spec> -config <cfg> ...` logs the config and exits as its status file says.
JUST = textwrap.dedent("""\
    #!/usr/bin/env bash
    all="$*"
    cfg=${all#*-config }
    cfg=${cfg%% *}
    echo "$cfg" >> "$TLA_CALLS"
    exit "$(cat "$TLA_STATUS/$(basename "$cfg")" 2>/dev/null || echo 0)"
    """)

EVERY = ["Exhaust.cfg", "Finding.cfg", "Random.cfg", "Seeded.cfg"]


class Tla(unittest.TestCase):
    def setUp(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        self.repo = Path(tempfile.mkdtemp(dir=ROOT / ".tmp"))
        self.addCleanup(shutil.rmtree, self.repo)
        (self.repo / "sh").mkdir()
        shutil.copy(ROOT / "sh/tla.sh", self.repo / "sh/tla.sh")
        verify = self.repo / "rs/pkg/verify"
        verify.mkdir(parents=True)
        (verify / "M.tla").write_text("spec")
        self.write("Exhaust.cfg", "exhaust")
        self.write("Seeded.cfg", "\\* Simulate: -simulate num=10 -seed 1")
        self.write("Random.cfg", "\\* Simulate: -simulate num=10")
        self.write("Finding.cfg", "\\* Open finding: broken")
        for path in ("bin", "status"):
            (self.repo / path).mkdir()
        just = self.repo / "bin/just"
        just.write_text(JUST)
        just.chmod(0o755)
        subprocess.run(["git", "init", "-q"], cwd=self.repo, check=True)
        subprocess.run(["git", "add", "-A"], cwd=self.repo, check=True)

    def write(self, name, text):
        (self.repo / "rs/pkg/verify" / name).write_text(text)

    def exits(self, name, status):
        (self.repo / "status" / name).write_text(str(status))

    def run_tla(self):
        calls = self.repo / "calls"
        calls.unlink(missing_ok=True)
        env = {
            **os.environ,
            "PATH": f"{self.repo / 'bin'}:{os.environ['PATH']}",
            "TLA_CALLS": str(calls),
            "TLA_STATUS": str(self.repo / "status"),
        }
        result = subprocess.run(["bash", "sh/tla.sh"], cwd=self.repo, env=env, capture_output=True, text=True)
        ran = sorted(Path(line).name for line in calls.read_text().split()) if calls.exists() else []
        return result, ran

    def test_every_config_runs(self):
        self.exits("Finding.cfg", 11)
        result, ran = self.run_tla()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ran, EVERY)

    def test_a_failure_does_not_hide_later_configs(self):
        self.exits("Finding.cfg", 11)
        self.exits("Exhaust.cfg", 12)
        result, ran = self.run_tla()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Exhaust.cfg: exit 12", result.stderr)
        self.assertEqual(ran, EVERY)

    def test_a_fixed_finding_is_noticed(self):
        self.exits("Finding.cfg", 0)
        result, _ = self.run_tla()
        self.assertEqual(result.returncode, 1)
        self.assertIn("its finding is fixed", result.stderr)

    def test_negative_control_requires_an_invariant_violation(self):
        self.write("Negative.cfg", "\\* Negative control: deliberately broken")
        self.exits("Finding.cfg", 11)
        for status in (0, 1, 11, 13, 14):
            with self.subTest(status=status):
                self.exits("Negative.cfg", status)
                result, _ = self.run_tla()
                self.assertEqual(result.returncode, 1)
                self.assertIn("Negative.cfg:", result.stderr)
                self.assertIn("ineffective" if status == 0 else "expected an invariant violation", result.stderr)

        self.exits("Negative.cfg", 12)
        result, _ = self.run_tla()
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
