#!/usr/bin/env python3
"""Check which of sh/gh/check.txt's lines sh/gh/check.sh runs, and that it reports each failure."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LIST = """\
# A comment names no group.
always touch a.ran
workflows sh/fail.sh one
workflows sh/fail.sh two
rust touch b.ran *.ran
"""


class CheckTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "sh/gh").mkdir(parents=True)
        for script in ("sh/gh/check.sh", "sh/workers.sh"):
            shutil.copy(ROOT / script, self.root / script)
        (self.root / "sh/gh/check.txt").write_text(LIST)
        fail = self.root / "sh/fail.sh"
        fail.write_text('#!/bin/sh\necho "$1" >"$1.ran"\nexit 3\n')
        fail.chmod(0o755)

    def check(self, *groups, jobs=""):
        """The exit status, the errors, and the files the checks wrote."""
        result = subprocess.run(
            ["bash", "sh/gh/check.sh", *groups],
            cwd=self.root,
            env=dict(os.environ, LOCAL_SUPERVISED="1", CHECK_TOOLING_JOBS=jobs),
            capture_output=True,
            text=True,
        )
        ran = {path.name.removesuffix(".ran") for path in self.root.glob("*.ran")}
        for path in self.root.glob("*.ran"):
            path.unlink()
        return result.returncode, result.stderr, ran

    def test_named_groups_run_alone(self):
        self.assertEqual(self.check("always"), (0, "", {"a"}))
        # A command's words are literal.
        self.assertEqual(self.check("always", "rust"), (0, "", {"a", "b", "*"}))

    def test_every_failure_is_reported_and_stops_nothing(self):
        for jobs in ("", "1"):
            with self.subTest(jobs=jobs):
                status, errors, ran = self.check(jobs=jobs)
                self.assertNotEqual(status, 0)
                self.assertEqual(ran, {"a", "b", "*", "one", "two"})
                for name in ("one", "two"):
                    self.assertIn(f"gh check: failed: sh/fail.sh {name}\n", errors)

    def test_an_unterminated_last_line_still_runs(self):
        (self.root / "sh/gh/check.txt").write_text(LIST.rstrip("\n"))
        self.assertEqual(self.check("rust"), (0, "", {"b", "*"}))

    def test_an_unknown_group_fails(self):
        for group in ("typo", ".*", "a.ways", "#", "always rust", r"ru\163t"):
            with self.subTest(group=group):
                status, errors, ran = self.check("always", group)
                self.assertEqual((status, ran), (2, set()))
                self.assertIn(f"'{group}'", errors)


if __name__ == "__main__":
    unittest.main()
