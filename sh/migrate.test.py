#!/usr/bin/env python3
"""Check the MIGRATE.md guard against real diffs in a scratch repository."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GUIDE = "# Migrating\n\n## 0.1 -> 0.2\n\nOld note.\n"


class MigrateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name)
        (self.repo / "sh").mkdir()
        (self.repo / "rs/pkg").mkdir(parents=True)
        for script in ("migrate.sh", "changed.sh"):
            shutil.copy(ROOT / "sh" / script, self.repo / "sh" / script)
        self.env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.env.pop("GITHUB_BASE_REF", None)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "test")
        self.git("config", "user.email", "test@example.com")
        self.git("config", "commit.gpgsign", "false")
        self.write("MIGRATE.md", GUIDE)
        self.write("rs/pkg/MIGRATE.md", GUIDE)
        self.commit()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.git("update-ref", "refs/remotes/origin/release", "HEAD")
        self.git("switch", "-qc", "feature")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.repo, env=self.env, capture_output=True, check=True)

    def write(self, path, text):
        (self.repo / path).write_text(text)

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "change")

    def check(self):
        return subprocess.run(
            ["bash", "sh/migrate.sh", "origin/main"], cwd=self.repo, env=self.env, text=True, capture_output=True
        )

    def test_unrelated_change_passes(self):
        self.write("README.md", "hi\n")
        self.commit()
        self.assertEqual(self.check().returncode, 0)

    def test_note_outside_the_cut_fails(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE + "\n### New break\n")
        self.write("MIGRATE.md", GUIDE.replace("Old", "Edited"))
        self.commit()
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("       MIGRATE.md\n", result.stderr)
        self.assertIn("rs/pkg/MIGRATE.md", result.stderr)
        self.assertIn("Impact section", result.stderr)

    def test_deleted_guide_passes(self):
        self.git("rm", "-q", "rs/pkg/MIGRATE.md")
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_guide_added_with_its_package_passes(self):
        (self.repo / "rs/new").mkdir()
        self.write("rs/new/Cargo.toml", "[package]\n")
        self.write("rs/new/MIGRATE.md", "# Migrating\n\n## Unreleased\n\n### A break\n")
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_guide_added_to_an_existing_package_fails(self):
        (self.repo / "rs/old").mkdir()
        self.write("rs/old/Cargo.toml", "[package]\n")
        self.commit()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.write("rs/old/MIGRATE.md", "# Migrating\n\n## Unreleased\n\n### A break\n")
        self.commit()
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rs/old/MIGRATE.md", result.stderr)

    def test_uncommitted_edit_fails(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE + "\nMore.\n")
        self.assertNotEqual(self.check().returncode, 0)

    def test_cut_adding_a_version_section_passes(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nNew note.\n\n## 0.1"))
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def land_cut(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nNew note.\n\n## 0.1"))
        self.commit()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")

    def test_fix_to_an_unpublished_section_passes(self):
        self.land_cut()
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nFixed note.\n\n## 0.1"))
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_fix_to_a_published_section_fails(self):
        self.land_cut()
        self.git("update-ref", "refs/remotes/origin/release", "HEAD")
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nFixed note.\n\n## 0.1"))
        self.commit()
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rs/pkg/MIGRATE.md", result.stderr)

    def test_cut_editing_published_history_fails(self):
        self.write(
            "rs/pkg/MIGRATE.md",
            GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nNew note.\n\n## 0.1").replace("Old", "Edited"),
        )
        self.commit()
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rs/pkg/MIGRATE.md", result.stderr)

    def test_cut_replacing_unreleased_passes(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## Unreleased\n\n### A break\n\n## 0.1"))
        self.commit()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.write(
            "rs/pkg/MIGRATE.md",
            GUIDE.replace("# Migrating", "# Migrating pkg").replace("## 0.1", "## 0.2 -> 0.3\n\n### A break\n\n## 0.1"),
        )
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_first_release_section_passes(self):
        (self.repo / "rs/new").mkdir()
        self.write("rs/new/Cargo.toml", "[package]\n")
        self.write("rs/new/MIGRATE.md", "# Migrating\n\n## Unreleased\n\n### A break\n")
        self.commit()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.write("rs/new/MIGRATE.md", "# Migrating new\n\n## 0.22\n\nFirst release.\n")
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_matching_release_passes(self):
        self.write("rs/pkg/MIGRATE.md", GUIDE + "\nPublished note.\n")
        self.commit()
        self.git("update-ref", "refs/remotes/origin/release", "HEAD")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_release_fails(self):
        self.git("update-ref", "-d", "refs/remotes/origin/release")
        self.write("rs/pkg/MIGRATE.md", GUIDE.replace("## 0.1", "## 0.2 -> 0.3\n\nNew note.\n\n## 0.1"))
        self.commit()
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("origin/release", result.stderr)


if __name__ == "__main__":
    unittest.main()
