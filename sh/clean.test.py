"""Exercise sh/clean.sh in an isolated repository with real linked worktrees."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("clean.sh").resolve()
OUTPUTS = ("c/moq/build", "cpp/moq/build", ".tmp/harness", ".tmp/ffi-size", "js/net/dist")


class Clean(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.repo = root / "main"
        self.repo.mkdir()
        self.env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        # A Git hook may have exported its own worktree.
        for key in subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True).split():
            self.env.pop(key, None)
        cargo = root / "cargo"
        cargo.write_text("#!/usr/bin/env bash\n[[ $1 == clean ]] || exit 1\necho clean >> calls\n[[ ! -f broken ]]\n")
        cargo.chmod(0o755)
        self.env["PATH"] = str(root) + os.pathsep + self.env["PATH"]
        self.call("git", "init", "-q")
        (self.repo / "sh").mkdir()
        shutil.copy(SCRIPT, self.repo / "sh")
        for file in ("Cargo.toml", "justfile", "py/source", "kt/source"):
            path = self.repo / file
            path.parent.mkdir(exist_ok=True)
            path.touch()
        self.call("git", "add", ".")
        self.call("git", "-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-qm", "fixture")
        self.other = root / "linked checkout"
        self.nested = self.repo / ".tmp/scratch"
        for tree in (self.other, self.nested):
            self.call("git", "worktree", "add", "-q", "--detach", tree)
        for tree in (self.repo, self.other, self.nested):
            for name in OUTPUTS:
                (tree / name).mkdir(parents=True)
                (tree / name / "artifact").touch()
            (tree / ".tmp/bun-install.lock").touch()
            (tree / ".tmp/notes").touch()
            (tree / "py/source").write_text("dirty")

    def call(self, *args, cwd=None):
        subprocess.run(args, cwd=cwd or self.repo, env=self.env, check=True)

    def test_all_reports_failures_and_continues(self):
        (self.repo / "broken").touch()
        result = subprocess.run(["sh/clean.sh", "all"], cwd=self.other, env=self.env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"clean failed in {self.repo}", result.stderr)
        self.assertFalse((self.nested / "c/moq/build").exists())

    def test_here_then_all_from_a_linked_worktree(self):
        self.call("sh/clean.sh")
        for tree in (self.repo, self.other, self.nested):
            for name in OUTPUTS:
                self.assertEqual((tree / name).exists(), tree != self.repo, tree / name)
        self.call("sh/clean.sh", "all", cwd=self.other)
        for tree in (self.repo, self.other, self.nested):
            self.assertEqual((tree / "calls").read_text().splitlines(), ["clean"] * (2 if tree == self.repo else 1))
            for name in OUTPUTS:
                self.assertFalse((tree / name).exists(), tree / name)
            self.assertTrue((tree / ".tmp/bun-install.lock").exists())
            self.assertTrue((tree / ".tmp/notes").exists())
            self.assertEqual((tree / "py/source").read_text(), "dirty")


if __name__ == "__main__":
    unittest.main()
