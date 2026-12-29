"""Verify that sh/api-diff/run.sh refuses a raised runtime floor, and what floors.py reads as one."""

import importlib.util
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("api_diff_floors", Path(__file__).with_name("floors.py"))
floors = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(floors)

FILES = {
    "pyproject.toml": '[project]\nname = "moq-ffi"\nrequires-python = ">=3.11"\n',
    "py/moq-rs/pyproject.toml": '[project]\nname = "moq-rs"\nrequires-python = ">=3.11"\n',
    "Cargo.toml": '[workspace]\n[workspace.package]\nrust-version = "1.96"\n',
    "rs/net/Cargo.toml": '[package]\nname = "net"\nrust-version.workspace = true\n',
    "rs/own/Cargo.toml": '[package]\nname = "own"\nrust-version = "1.90"\n',
    "rs/bench/Cargo.toml": '[package]\nname = "bench"\npublish = false\nrust-version = "1.90"\n',
    "js/net/package.json": json.dumps(
        {"name": "@moq/net", "scripts": {"release": "x"}, "engines": {"node": "^20.19 || >=22"}}
    ),
    "js/watch/package.json": json.dumps({"name": "@moq/watch", "scripts": {"release": "x"}}),
    "js/common/package.json": json.dumps({"name": "@moq/common", "private": True, "engines": {"node": ">=20"}}),
}


class MinimumTest(unittest.TestCase):
    def test_reads_each_ecosystems_ranges(self):
        for spec, expected in {
            ">=3.11": (3, 11, 0),
            ">= 3.11, <3.14, !=3.12.1": (3, 11, 0),
            "~=3.11": (3, 11, 0),
            "==3.11.*": (3, 11, 0),
            "1.96": (1, 96, 0),
            "1.96.1": (1, 96, 1),
            "^20.19.0 || >=22.12": (20, 19, 0),
            ">=20 <23": (20, 0, 0),
            "20.x": (20, 0, 0),
            "<23": (0, 0, 0),
            "*": (0, 0, 0),
        }.items():
            self.assertEqual(floors.minimum(spec), expected, spec)

    def test_compares_numerically(self):
        self.assertLess(floors.minimum(">=3.9"), floors.minimum(">=3.11"))

    def test_refuses_a_range_it_cannot_read(self):
        for spec in (">3.10", "18 - 20", ">=22.0.0-rc.1", "lts/*", ">=3.11rc1"):
            with self.assertRaises(ValueError, msg=spec):
                floors.minimum(spec)


class DenyTest(unittest.TestCase):
    """`run.sh --deny floors` over a repository whose baseline is its only commit."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for path in ("sh/jq.sh", "sh/workers.sh", "sh/api-diff/run.sh", "sh/api-diff/floors.py"):
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / path, self.root / path)
        for path, text in FILES.items():
            self.write(path, text)
        self.git("init", "-q")
        self.git("add", ".")
        self.git("-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "base")

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True)

    def write(self, path, text):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def edit(self, path, old, new):
        self.assertIn(old, FILES[path])
        self.write(path, FILES[path].replace(old, new))

    def deny(self, base="HEAD"):
        env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"} | {"API_DIFF_BASE": base}
        return subprocess.run(
            ["sh/api-diff/run.sh", "--deny", "floors"], cwd=self.root, env=env, capture_output=True, text=True
        )

    def assert_break(self, *rows):
        result = self.deny()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual([line for line in result.stdout.splitlines() if line.endswith("| break |")], list(rows))

    def assert_pass(self, *rows):
        result = self.deny()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for row in rows:
            self.assertIn(row, result.stdout.splitlines())

    def test_unchanged_passes(self):
        self.assert_pass("| runtime floors | HEAD | unchanged |")

    def test_raised_python_fails(self):
        self.edit("pyproject.toml", "3.11", "3.12")
        self.edit("py/moq-rs/pyproject.toml", "3.11", "3.12")
        self.assert_break(
            "| moq-ffi requires-python >=3.12 | >=3.11 | break |", "| moq-rs requires-python >=3.12 | >=3.11 | break |"
        )

    def test_raised_workspace_rust_fails_its_published_inheritors(self):
        self.edit("Cargo.toml", "1.96", "1.97")
        self.assert_break("| net rust-version 1.97 | 1.96 | break |")

    def test_raised_crate_rust_fails(self):
        self.edit("rs/own/Cargo.toml", "1.90", "1.91")
        self.assert_break("| own rust-version 1.91 | 1.90 | break |")

    def test_raised_engine_fails(self):
        self.edit("js/net/package.json", "^20.19 || ", "")
        self.assert_break("| @moq/net engines.node >=22 | ^20.19 \\|\\| >=22 | break |")

    def test_first_declared_engine_fails(self):
        self.edit("js/watch/package.json", '"scripts"', '"engines": {"node": ">=20"}, "scripts"')
        self.assert_break("| @moq/watch engines.node >=20 | none | break |")

    def test_lowered_or_dropped_floors_pass(self):
        self.edit("pyproject.toml", "3.11", "3.9")
        self.edit("py/moq-rs/pyproject.toml", 'requires-python = ">=3.11"\n', "")
        self.edit("Cargo.toml", "1.96", "1.95")
        self.edit("js/net/package.json", "20.19", "18")
        self.assert_pass(
            "| moq-ffi requires-python >=3.9 | >=3.11 | lowered |",
            "| moq-rs requires-python none | >=3.11 | lowered |",
            "| net rust-version 1.95 | 1.96 | lowered |",
            "| @moq/net engines.node ^18 \\|\\| >=22 | ^20.19 \\|\\| >=22 | lowered |",
        )

    def test_unpublished_and_new_packages_pass(self):
        self.edit("rs/bench/Cargo.toml", "1.90", "1.99")
        self.edit("js/common/package.json", ">=20", ">=24")
        self.write("rs/new/Cargo.toml", '[package]\nname = "new"\nrust-version = "1.99"\n')
        self.assert_pass("| runtime floors | HEAD | unchanged |")

    def test_missing_baseline_or_unreadable_range_is_an_error(self):
        self.assertNotEqual(self.deny("absent").returncode, 0)
        self.edit("pyproject.toml", ">=3.11", ">3.11")
        result = self.deny()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported version range", result.stderr)


class RepositoryTest(unittest.TestCase):
    def test_covers_every_published_package(self):
        """Its own manifest reading agrees with Cargo's, and it finds both wheels and the npm packages."""
        found = floors.floors(
            floors.git("ls-files").splitlines(),
            lambda path: (ROOT / path).read_text(),
        )
        metadata = json.loads(
            subprocess.run(
                ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
        )
        self.assertEqual(
            {name: spec for (name, floor), spec in found.items() if floor == "rust-version"},
            {p["name"]: p["rust_version"] for p in metadata["packages"] if p["publish"] != []},
        )
        self.assertEqual({name for name, floor in found if floor == "requires-python"}, {"moq-ffi", "moq-rs"})
        self.assertIn(("@moq/net", "engines"), found)


if __name__ == "__main__":
    unittest.main()
