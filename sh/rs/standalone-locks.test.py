"""Exercise discovery and lock repair in a checkout that only reaches a local registry."""

import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("standalone-locks.py")
CONSUMERS = ("bench", "another/new workspace")


class StandaloneLocksTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.registry = Path(temp.name) / "registry"
        (self.registry / "index").mkdir(parents=True)
        home = Path(temp.name) / "cargo"
        home.mkdir()
        (home / "config.toml").write_text(
            f'[source.crates-io]\nreplace-with = "local"\n[source.local]\nlocal-registry = "{self.registry}"\n'
        )
        self.env = dict(os.environ, CARGO_HOME=str(home), CARGO_NET_OFFLINE="true")
        for name in ("AUTHOR", "COMMITTER"):
            self.env |= {f"GIT_{name}_NAME": "test", f"GIT_{name}_EMAIL": "test@localhost"}
        self.publish("leaf", "1.0.0")
        self.publish("other", "1.0.0")

        self.repo = Path(temp.name) / "repo"
        self.repo.mkdir()
        self.run_in(self.repo, "git", "init", "-q", "-b", "main")
        self.pin_root()
        # An untracked lock has no manifest.
        (self.repo / "ignored").mkdir()
        (self.repo / "ignored/Cargo.lock").touch()
        self.crate("shared", 'leaf = "1"')
        self.locks = []
        for path in CONSUMERS:
            shared = os.path.relpath(self.repo / "shared", self.repo / path)
            self.crate(path, f'other = "1"\nshared = {{ path = "{shared}" }}', "[workspace]\n")
            self.run_in(self.repo / path, "cargo", "generate-lockfile")
            self.locks.append(self.repo / path / "Cargo.lock")
        self.run_in(self.repo, "git", "add", "-f", "Cargo.lock", "shared", *CONSUMERS)
        self.commit("fork")
        # Later releases a plain relock would reach for.
        for version in ("1.1.0", "1.2.0"):
            self.publish("leaf", version)
            self.publish("other", version)

    def run_in(self, cwd, *args):
        return subprocess.run(args, cwd=cwd, env=self.env, check=True, capture_output=True, text=True).stdout

    def commit(self, message):
        self.run_in(self.repo, "git", "commit", "-qam", message)

    def publish(self, name, version):
        """Add a dependency-free crate to the local registry."""
        file = io.BytesIO()
        with tarfile.open(fileobj=file, mode="w:gz") as tar:
            manifest = f'[package]\nname = "{name}"\nversion = "{version}"\nedition = "2024"\n'
            for path, text in (("Cargo.toml", manifest), ("src/lib.rs", "")):
                info = tarfile.TarInfo(f"{name}-{version}/{path}")
                info.size = len(text)
                tar.addfile(info, io.BytesIO(text.encode()))
        (self.registry / f"{name}-{version}.crate").write_bytes(file.getvalue())
        entry = {"name": name, "vers": version, "deps": [], "features": {}, "yanked": False}
        entry["cksum"] = hashlib.sha256(file.getvalue()).hexdigest()
        index = self.registry / "index" / name[:2] / name[2:4] / name
        index.parent.mkdir(parents=True, exist_ok=True)
        with index.open("a") as lines:
            lines.write(json.dumps(entry) + "\n")

    def crate(self, path, dependencies, header=""):
        directory = self.repo / path
        (directory / "src").mkdir(parents=True, exist_ok=True)
        (directory / "src/lib.rs").touch()
        name = "shared" if path == "shared" else "consumer"
        (directory / "Cargo.toml").write_text(
            f'{header}[package]\nname = "{name}"\nversion = "1.0.0"\nedition = "2024"\n[dependencies]\n{dependencies}\n'
        )

    def pin_root(self, **pins):
        source = "registry+https://github.com/rust-lang/crates.io-index"
        (self.repo / "Cargo.lock").write_text(
            "".join(f'[[package]]\nname = "{n}"\nversion = "{v}"\nsource = "{source}"\n' for n, v in pins.items())
        )

    def script(self, *args):
        return subprocess.run(
            [sys.executable, SCRIPT, *args], cwd=self.repo, env=self.env, capture_output=True, text=True
        )

    def passes(self, *args):
        result = self.script(*args)
        self.assertEqual(result.returncode, 0, result.stderr)

    def pins(self, lock):
        return {p["name"]: p["version"] for p in tomllib.loads(lock.read_text())["package"] if "source" in p}

    def test_a_forced_move_takes_the_root_version(self):
        self.passes("--check")
        before = [lock.read_bytes() for lock in self.locks]
        self.crate("shared", 'leaf = "1.1"')
        self.pin_root(leaf="1.1.0", other="1.1.0")
        self.assertNotEqual(self.script("--check").returncode, 0)
        self.assertEqual([lock.read_bytes() for lock in self.locks], before)
        for mode in ("--land",), ():
            with self.subTest(mode=mode):
                for lock, text in zip(self.locks, before, strict=True):
                    lock.write_bytes(text)
                self.passes(*mode)
                # 1.2.0 is out, and nothing requires a newer `other`.
                for lock in self.locks:
                    self.assertEqual(self.pins(lock), {"leaf": "1.1.0", "other": "1.0.0"})
                after = [lock.read_bytes() for lock in self.locks]
                self.passes(*mode)
                self.assertEqual([lock.read_bytes() for lock in self.locks], after)
                self.passes("--check")

    def test_landing_refuses_a_version_the_root_does_not_pin(self):
        self.crate("shared", 'leaf = "1.1"')
        result = self.script("--land")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("leaf 1.2.0 is in neither", result.stderr)
        # The author may choose it.
        self.passes()
        self.passes("--check")

    def test_landing_refuses_to_drop_the_pull_requests_upgrade(self):
        lock = self.locks[0]
        self.run_in(self.repo, "git", "checkout", "-qb", "pull")
        self.run_in(lock.parent, "cargo", "update", "other", "--precise", "1.1.0")
        self.commit("upgrade")
        self.run_in(self.repo, "git", "checkout", "-q", "main")
        self.crate("shared", 'leaf = "1.1"')
        self.pin_root(leaf="1.1.0")
        self.commit("base")
        # The watcher takes the base's copy of a conflicted generated file.
        tree = self.run_in(self.repo, "git", "rev-parse", "main^{tree}").strip()
        merge = self.run_in(self.repo, "git", "commit-tree", tree, "-p", "pull", "-p", "main", "-m", "merge").strip()
        self.run_in(self.repo, "git", "checkout", "-q", merge)
        result = self.script("--land")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the pull request's other 1.1.0 would be lost", result.stderr)

        # A merge that kept the upgrade passes.
        self.run_in(self.repo, "git", "checkout", "-qf", merge)
        self.run_in(self.repo, "git", "checkout", "pull", "--", "bench/Cargo.lock")
        self.passes("--land")
        self.assertEqual(self.pins(lock), {"leaf": "1.1.0", "other": "1.1.0"})


if __name__ == "__main__":
    unittest.main()
