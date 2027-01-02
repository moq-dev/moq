#!/usr/bin/env python3
"""Exercise the text gate in a real Git repository."""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EM_DASH = "\u2014"


class TextTests(unittest.TestCase):
    def setUp(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=ROOT / ".tmp")
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name)
        (self.repo / "sh").mkdir()
        shutil.copy(ROOT / "sh/text.sh", self.repo / "sh/text.sh")
        self.env = dict(os.environ, LC_ALL="C", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "test")
        self.git("config", "user.email", "test@example.com")
        self.git("config", "commit.gpgsign", "false")
        self.git("add", ".")
        self.git("commit", "-qm", "base")

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, env=self.env, text=True, capture_output=True, check=True)

    def write(self, name, data):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data if isinstance(data, bytes) else data.encode())

    def check(self, cwd=None):
        return subprocess.run(
            ["bash", str(self.repo / "sh/text.sh")], cwd=cwd or self.repo, env=self.env, text=True, capture_output=True
        )

    def test_plain_punctuation_and_other_unicode_pass(self):
        self.write("text.md", "a - b, c: café (d).\n")
        self.git("add", ".")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_reports_committed_staged_and_worktree_text(self):
        self.write("old file.md", f"first line\nold {EM_DASH} text\n")
        self.git("add", ".")
        self.git("commit", "-qm", "old text")
        self.write("staged.ts", f"// staged {EM_DASH} text\n")
        self.git("add", ".")
        self.write("sh/text.sh", (self.repo / "sh/text.sh").read_text() + f"# worktree {EM_DASH} text\n")
        result = self.check(cwd=self.repo / "sh")
        self.assertEqual(result.returncode, 1, result.stderr)
        for location in ("old file.md:2:", "staged.ts:1:", "sh/text.sh:"):
            self.assertIn(location, result.stdout)
        self.assertIn("em dashes are forbidden", result.stderr)

    def test_binary_lockfiles_and_ignored_files_are_excluded(self):
        self.write(".gitignore", "ignored.md\n")
        self.write("ignored.md", EM_DASH)
        self.write("binary.bin", b"\0" + EM_DASH.encode())
        for name in ("Cargo.lock", "nested/bun.lock", "nested/pubspec.lock", "flake.lock"):
            self.write(name, EM_DASH)
        # Excluded both before and after they are added.
        for state in ("untracked", "tracked"):
            with self.subTest(state=state):
                result = self.check()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "")
                self.git("add", ".")

    def test_untracked_files_are_checked(self):
        self.write("quest/new.md", f"new {EM_DASH} text\n")
        self.write("rs/new/src/lib.rs", "#[doc(hidden)]\n")
        result = self.check(cwd=self.repo / "sh")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("quest/new.md:1:", result.stdout)
        self.assertIn("rs/new/src/lib.rs:1:", result.stdout)

    def test_submodule_recurse_config_is_ignored(self):
        self.git("config", "submodule.recurse", "true")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_hidden_generated_and_extensionless_text_are_checked(self):
        for name in (".github/workflow.yml", "AGENTS.md", "generated/output.ts", "clock.ts", "LICENSE"):
            with self.subTest(name=name):
                self.write(name, EM_DASH)
                self.git("add", name)
                result = self.check()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"{name}:1:", result.stdout)
                self.git("rm", "-f", name)

    def test_doc_hidden_fails_only_in_rust(self):
        self.write("notes.md", "#[doc(hidden)]\n")
        self.git("add", ".")
        self.assertEqual(self.check().returncode, 0)
        for text in ("#[doc(hidden)]", "#[cfg_attr(test, doc( hidden ))]", '#[doc(alias = "Old", hidden)]'):
            with self.subTest(text=text):
                self.write("src/vendor/lib.rs", f"pub mod a;\n{text}\n")
                self.git("add", ".")
                result = self.check()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("src/vendor/lib.rs:2:", result.stdout)
                self.assertIn("doc(hidden)] is forbidden", result.stderr)

    def test_every_violation_is_reported(self):
        self.write("a.rs", f"// {EM_DASH}\n#[doc(hidden)]\n")
        self.git("add", ".")
        result = self.check()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("em dashes are forbidden", result.stderr)
        self.assertIn("doc(hidden)] is forbidden", result.stderr)

    def test_every_search_caps_git_grep_threads(self):
        trace = self.repo / ".git/trace.json"
        self.env.update(GIT_TRACE2_EVENT=str(trace), GIT_TRACE2_CONFIG_PARAMS="grep.threads")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [json.loads(line) for line in trace.read_text().splitlines()]
        searches = {event["sid"] for event in events if event["event"] == "cmd_name" and event["name"] == "grep"}
        capped = {
            event["sid"]
            for event in events
            if event["event"] == "def_param" and (event["param"], event["value"]) == ("grep.threads", "8")
        }
        self.assertTrue(searches)
        self.assertEqual(searches, capped)

    def test_git_errors_fail(self):
        self.git("config", "grep.patternType", "invalid")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid", result.stderr)

    @unittest.skipIf(not hasattr(os, "geteuid") or os.geteuid() == 0, "needs POSIX file modes and a non-root user")
    def test_unreadable_tracked_file_fails(self):
        self.write("unreadable.md", "plain text\n")
        self.git("add", ".")
        path = self.repo / "unreadable.md"
        path.chmod(0)
        self.addCleanup(path.chmod, 0o644)
        result = self.check()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("unreadable.md", result.stderr)
        self.assertIn("could not scan", result.stderr)


if __name__ == "__main__":
    unittest.main()
