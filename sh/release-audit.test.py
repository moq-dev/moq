#!/usr/bin/env python3
"""The release-plz audit leaves a linked worktree untouched, whether it passes or fails."""

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = '[package]\nname = "shared"\nversion = "0.1.0"\nedition = "2024"\ndescription = "x"\nlicense = "MIT"\n'


class ReleaseAudit(unittest.TestCase):
    def setUp(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=ROOT / ".tmp", prefix="release-audit-test-")
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name)
        self.env = dict(os.environ, CARGO_NET_OFFLINE="true", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        # The pre-push hook runs this test with its own repository exported.
        for name in self.call(ROOT, "git", "rev-parse", "--local-env-vars").stdout.split():
            self.env.pop(name, None)
        main = self.main = self.temp / "main"
        self.write(main / "Cargo.toml", '[workspace]\nmembers = ["rs/*"]\nresolver = "2"\n')
        self.write(main / "rs/shared/Cargo.toml", MANIFEST)
        self.write(main / "rs/shared/src/lib.rs", "pub fn original() {}\n")
        self.write(main / ".gitignore", ".tmp/\n.direnv\ntarget\n")
        self.write(main / ".release-plz.toml", (ROOT / ".release-plz.toml").read_text())
        self.call(main, "cargo", "generate-lockfile", "--offline")
        self.call(main, "git", "init", "-q", "-b", "main")
        self.call(main, "git", "config", "user.name", "Fixture")
        self.call(main, "git", "config", "user.email", "fixture@example.com")
        self.commit("chore: baseline")
        self.call(main, "git", "tag", "shared-v0.1.0")
        self.registry = self.temp / "registry"
        shutil.copytree(main / "rs", self.registry / "rs")
        shutil.copy(main / "Cargo.toml", self.registry)
        self.write(main / "rs/shared/src/lib.rs", "pub fn original() {}\npub fn added() {}\n")
        self.commit("fix: add a function")

        # A linked worktree in use: staged, unstaged, and untracked edits, plus the dev shell's symlink.
        self.tree = self.temp / "linked"
        self.call(main, "git", "worktree", "add", "-q", "-b", "candidate", str(self.tree))
        (self.tree / ".direnv").symlink_to("/nix/store")
        self.write(self.tree / "staged", "staged\n")
        self.call(self.tree, "git", "add", "staged")
        self.write(self.tree / "rs/shared/src/lib.rs", "pub fn unstaged() {}\n")
        self.write(self.tree / "untracked", "untracked\n")

    def write(self, path, content):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def call(self, cwd, *args, ok=True):
        result = subprocess.run(args, cwd=cwd, env=self.env, capture_output=True, text=True)
        if ok:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def commit(self, message):
        self.call(self.main, "git", "add", ".")
        self.call(self.main, "git", "commit", "-qm", message)

    def snapshot(self):
        """Both checkouts' files, HEADs, and indexes, and the refs they share."""
        gitdir = self.main / ".git"
        paths = [p for tree in (self.main, self.tree) for p in tree.rglob("*") if p.is_file()]
        files = {p: p.read_bytes() for p in paths if not {".git", ".tmp"} & set(p.relative_to(self.temp).parts)}
        for private in (gitdir, gitdir / "worktrees/linked"):
            files |= {private / name: (private / name).read_bytes() for name in ("HEAD", "index")}
        refs = self.call(self.main, "git", "for-each-ref").stdout
        return files, refs, self.call(self.main, "git", "worktree", "list", "--porcelain").stdout

    def audit(self, *args, ok=True):
        """Run the audit as a Git hook would, asserting that it changes and leaves nothing."""
        before = self.snapshot()
        gitdir = self.main / ".git/worktrees/linked"
        self.env |= {"GIT_DIR": str(gitdir), "GIT_INDEX_FILE": str(gitdir / "index")}
        script = [sys.executable, str(ROOT / "sh/release-audit.py"), "--root", str(self.tree), *args]
        result = self.call(self.tree, *script, ok=ok)
        del self.env["GIT_DIR"], self.env["GIT_INDEX_FILE"]
        self.assertEqual(self.snapshot(), before)
        self.assertEqual([p.name for p in (self.tree / ".tmp").glob("release-audit-*")], [])
        return result

    def test_prints_bumps(self):
        output = self.audit("HEAD", "--", "--registry-manifest-path", str(self.registry / "Cargo.toml")).stdout
        self.assertIn("`shared`: 0.1.0 -> 0.1.1", output)
        patch = (self.tree / ".tmp/release-audit.patch").read_text()
        self.assertIn('+version = "0.1.1"', patch)
        self.assertIn("add a function", patch)

    def test_failure_partway(self):
        # Fail as release-plz does on a lock conflict: detached, with edits staged and unstaged.
        fake = self.temp / "bin/release-plz"
        self.write(
            fake,
            "#!/bin/sh\nset -e\n[ ! -e .direnv ]\ngit checkout -q --detach HEAD~1\necho broken > Cargo.toml\n"
            "git add .\necho worse > Cargo.toml\necho reached\nexit 1\n",
        )
        fake.chmod(0o755)
        self.env["PATH"] = f"{fake.parent}:{self.env['PATH']}"
        result = self.audit(ok=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("reached", result.stdout)
        self.assertFalse((self.tree / ".tmp/release-audit.patch").exists())

    def test_refuses_truncated_history(self):
        source = self.main
        for name in ("main", "linked"):
            shallow = self.temp / f"shallow-{name}"
            self.call(self.temp, "git", "clone", "-q", "--depth=1", f"file://{source}", str(shallow))
            tree = shallow
            if name == "linked":
                tree = self.temp / "shallow-tree"
                self.call(shallow, "git", "worktree", "add", "-q", str(tree))
            script = (sys.executable, str(ROOT / "sh/release-audit.py"), "--root", str(tree))
            result = self.call(tree, *script, ok=False)
            self.assertEqual(result.returncode, 1)
            self.assertIn("--unshallow", result.stderr)


if __name__ == "__main__":
    unittest.main()
