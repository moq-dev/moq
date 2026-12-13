#!/usr/bin/env python3
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import legacy_fuzz


class Features(unittest.TestCase):
    def test_adds_fuzz_only_where_the_base_declares_it(self):
        with tempfile.TemporaryDirectory() as repo:
            git = [
                "git",
                "-C",
                repo,
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ]
            subprocess.run([*git, "init", "-q"], check=True)
            for package, feature in (("kuic", "fuzz"), ("moq-net", "_fuzz")):
                manifest = Path(repo) / "rs" / package / "Cargo.toml"
                manifest.parent.mkdir(parents=True)
                manifest.write_text(f'[package]\nname = "{package}"\n\n[features]\n{feature} = []\n')
            subprocess.run([*git, "add", "-A"], check=True)
            subprocess.run([*git, "commit", "-q", "-m", "base"], check=True)
            cwd = os.getcwd()
            os.chdir(repo)
            try:
                self.assertEqual(
                    legacy_fuzz.features("HEAD", "a/bench,kuic/_fuzz,moq-net/_fuzz,gone/_fuzz"),
                    "a/bench,kuic/_fuzz,kuic/fuzz,moq-net/_fuzz,gone/_fuzz",
                )
                with self.assertRaises(subprocess.CalledProcessError):
                    legacy_fuzz.features("missing", "kuic/_fuzz")
            finally:
                os.chdir(cwd)


if __name__ == "__main__":
    unittest.main()
