#!/usr/bin/env python3
"""Tests for bench/targets.py's member matching and base-only targets."""

import contextlib
import importlib.util
import io
import os
import subprocess
import tempfile
import unittest
import unittest.mock
from pathlib import Path

spec = importlib.util.spec_from_file_location("targets", Path(__file__).with_name("targets.py"))
targets = importlib.util.module_from_spec(spec)
spec.loader.exec_module(targets)


def write(root: Path, path: str, text: str) -> None:
    (root / path).parent.mkdir(parents=True, exist_ok=True)
    (root / path).write_text(text)


class TargetsTest(unittest.TestCase):
    def test_member_glob_stays_in_one_directory(self):
        self.assertTrue(targets.matches("rs/kio", "rs/*"))
        self.assertFalse(targets.matches("rs/kio/verify", "rs/*"))
        self.assertTrue(targets.matches("rs/kio/macros", "rs/kio/macros"))

    def test_base_only_targets_and_features(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args: str) -> None:
                env = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
                subprocess.run(["git", "-C", directory, *args], check=True, capture_output=True, env=env)

            git("init", "-q")
            write(root, "Cargo.toml", '[workspace]\nmembers = ["rs/*"]\nexclude = ["rs/gone"]\n')
            write(root, "rs/a/Cargo.toml", '[package]\nname = "a"\n[[bench]]\nname = "kept"\n')
            write(root, "rs/a/verify/Cargo.toml", '[package]\nname = "v"\n[[bench]]\nname = "nested"\n')
            removed = (
                '[package]\nname = "b"\n[features]\nx = []\n[[bench]]\nname = "removed"\nrequired-features = ["x"]\n'
            )
            write(root, "rs/b/Cargo.toml", removed)
            renamed = (
                '[package]\nname = "c"\n[features]\n{0} = []\n[[bench]]\nname = "{0}"\nrequired-features = ["{0}"]\n'
            )
            write(root, "rs/c/Cargo.toml", renamed.format("old"))
            git("add", "-A")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base")
            (root / "rs/b/Cargo.toml").unlink()
            write(root, "rs/c/Cargo.toml", renamed.format("new"))

            targets.ROOT = root
            self.assertEqual(targets.targets(targets.Tree(None)), ({"kept", "new"}, {"c/new"}))
            self.assertEqual(targets.targets(targets.Tree("HEAD")), ({"kept", "old", "removed"}, {"b/x", "c/old"}))
            # Both sides' features, including a renamed one only one side of `c` declares, since
            # swole passes each side only those it declares.
            out = io.StringIO()
            with contextlib.redirect_stdout(out), unittest.mock.patch("sys.argv", ["targets.py", "HEAD"]):
                targets.main()
            self.assertEqual(out.getvalue().split("\n")[-2], "b/x,c/new,c/old")


if __name__ == "__main__":
    unittest.main()
