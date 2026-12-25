"""Run sh/api-diff/run.sh's Rust diff offline, on a workspace whose dependency has a newer release."""

import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
# `dep` 1.0.0 is not unwind safe and 1.1.0 is, as tokio 1.54 and 1.55 were.
DEP = {
    "1.0.0": "pub struct Inner(std::cell::UnsafeCell<u8>);\n",
    "1.1.0": "pub struct Inner(u8);\n",
}
# `hidden` has a private feature, so run.sh documents it alone.
CRATES = {"plain": "", "hidden": "[features]\n_private = []\n"}
# `base` exports `hook` only under a private feature, which its dependent `user` turns on. The
# release still called it `hooks`. Both sides document each alone.
HOOKED = {
    "base": ("[features]\n_hooks = []\n", '#[cfg(feature = "_hooks")]\npub fn hook() {}\n'),
    "user": (
        '[dependencies]\nbase = { path = "../base", version = "0.1", features = ["_hooks"] }\n\n'
        "[features]\nextra = []\n_private = []\n",
        '#[cfg(feature = "extra")]\npub fn extra() { base::hook() }\n'
        '#[cfg(feature = "_private")]\npub fn private() {}\n',
    ),
}
# `facade` released `Item` itself, then moved it to `home` and re-exports it at its old path.
ITEM = "pub struct Item {\n    pub kept: u8,\n    pub dropped: u8,\n}\n"
MOVED = {
    "home": ("", "", ITEM),
    "facade": ('[dependencies]\nhome = { path = "../home", version = "0.1" }\n', ITEM, "pub use home::Item;\n"),
}
# Answers the crates.io index with each crate's one release.
CURL = """#!/usr/bin/env bash
while (($#)); do
    case "$1" in
        -o) out=$2 && shift ;;
        https:*) name=${1##*/} ;;
    esac
    shift
done
features='{}'
case $name in
    hidden) features='{"_private":[]}' ;;
    base) features='{"hooks":[]}' ;;
    user) features='{"extra":[],"_private":[]}' ;;
esac
printf '{"name":"%s","vers":"0.1.0","yanked":false,"features":%s}\\n' "$name" "$features" >"$out"
printf 200
"""


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def checksum(name, version):
    return hashlib.sha256(f"{name} {version}".encode()).hexdigest()


def package(name, version, rest=""):
    return f'[package]\nname = "{name}"\nversion = "{version}"\nedition = "2021"\n\n{rest}'


class Rust(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name) / "repo"
        # Tests running beside this one import from here, so Python's cache files come and go.
        shutil.copytree(ROOT / "sh/api-diff", self.repo / "sh/api-diff", ignore=shutil.ignore_patterns("__pycache__"))
        for script in ("sh/jq.sh", "sh/rs/lock-seeds.py"):
            write(self.repo / script, (ROOT / script).read_text())

        for version, source in DEP.items():
            self.vendor("dep", version, package("dep", version), source)
        for name, features in CRATES.items():
            manifest = package(name, "0.1.0", f'[dependencies]\ndep = "1"\n\n{features}')
            source = "pub struct Outer(pub dep::Inner);\n"
            self.vendor(name, "0.1.0", manifest, source)
            write(self.repo / name / "Cargo.toml", manifest)
            write(self.repo / name / "src/lib.rs", source)
        write(self.repo / "Cargo.toml", f'[workspace]\nresolver = "2"\nmembers = {json.dumps(list(CRATES))}\n')
        write(
            self.repo / ".cargo/config.toml",
            '[source.crates-io]\nreplace-with = "vendored"\n\n[source.vendored]\ndirectory = "vendor"\n',
        )
        bin_dir = Path(temp.name) / "bin"
        write(bin_dir / "curl", CURL)
        (bin_dir / "curl").chmod(0o755)
        self.env = {
            **{k: v for k, v in os.environ.items() if k not in ("CARGO_TARGET_DIR", "GITHUB_STEP_SUMMARY")},
            "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
            "XDG_CACHE_HOME": str(Path(temp.name) / "cache"),
            "CARGO_NET_OFFLINE": "true",
        }
        self.run_in("git", "init", "-q")

    def vendor(self, name, version, manifest, source):
        """Add a release to the directory Cargo reads as crates.io."""
        crate = self.repo / "vendor" / f"{name}-{version}"
        write(crate / "Cargo.toml", manifest)
        write(crate / "src/lib.rs", source)
        write(crate / ".cargo-checksum.json", json.dumps({"files": {}, "package": checksum(name, version)}))

    def lock(self, version):
        """Lock the workspace to this release of `dep`."""
        source = "registry+https://github.com/rust-lang/crates.io-index"
        entries = [
            f'name = "dep"\nversion = "{version}"\nsource = "{source}"\nchecksum = "{checksum("dep", version)}"\n'
        ]
        entries += [f'name = "{name}"\nversion = "0.1.0"\ndependencies = ["dep"]\n' for name in CRATES]
        write(self.repo / "Cargo.lock", "version = 4\n\n" + "\n".join(f"[[package]]\n{e}" for e in entries))

    def add_hooked(self):
        """Replace the workspace's crates with `base` and `user`, and release both."""
        for name, (manifest, source) in HOOKED.items():
            manifest = package(name, "0.1.0", manifest)
            write(self.repo / name / "Cargo.toml", manifest)
            write(self.repo / name / "src/lib.rs", source)
            released = manifest.replace("_hooks", "hooks").replace('path = "../base", ', "")
            self.vendor(name, "0.1.0", released, source.replace("_hooks", "hooks"))
        write(self.repo / "Cargo.toml", f'[workspace]\nresolver = "2"\nmembers = {json.dumps(list(HOOKED))}\n')
        write(
            self.repo / "Cargo.lock",
            'version = 4\n\n[[package]]\nname = "base"\nversion = "0.1.0"\n\n'
            '[[package]]\nname = "user"\nversion = "0.1.0"\ndependencies = ["base"]\n',
        )

    def add_moved(self):
        """Replace the workspace's crates with `home` and `facade`, and release both from before the move."""
        for name, (manifest, released, source) in MOVED.items():
            self.vendor(name, "0.1.0", package(name, "0.1.0"), released)
            write(self.repo / name / "Cargo.toml", package(name, "0.1.0", manifest))
            write(self.repo / name / "src/lib.rs", source)
        write(self.repo / "Cargo.toml", f'[workspace]\nresolver = "2"\nmembers = {json.dumps(list(MOVED))}\n')
        write(
            self.repo / "Cargo.lock",
            'version = 4\n\n[[package]]\nname = "facade"\nversion = "0.1.0"\ndependencies = ["home"]\n\n'
            '[[package]]\nname = "home"\nversion = "0.1.0"\n',
        )

    def functions(self, rustdoc):
        """The functions a rustdoc JSON file documents."""
        index = json.loads((self.repo / "target" / rustdoc).read_text())["index"]
        return sorted(item["name"] for item in index.values() if "function" in item["inner"])

    def run_in(self, *args):
        done = subprocess.run(args, cwd=self.repo, env=self.env, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        return done.stdout

    def test_a_dependency_release_is_no_break(self):
        # The newest release first, so the second run finds a baseline cached against it.
        for version in ("1.1.0", "1.0.0"):
            with self.subTest(locked=version):
                self.lock(version)
                report = self.run_in("sh/api-diff/run.sh", "--deny", "rust")
                for name in CRATES:
                    self.assertIn(f"| {name} | 0.1.0 | unchanged |", report)

    def test_a_dependent_leaks_no_private_feature(self):
        self.add_hooked()
        # The second run reads the baselines the first one cached.
        for baselines in ("cold", "cached"):
            with self.subTest(baselines=baselines):
                report = self.run_in("sh/api-diff/run.sh", "--deny", "rust")
                for name in HOOKED:
                    self.assertIn(f"| {name} | 0.1.0 | unchanged |", report)
                for side in ("doc", "api-diff-baseline/doc"):
                    self.assertEqual(self.functions(f"{side}/base.json"), [])
                    self.assertEqual(self.functions(f"{side}/user.json"), ["extra"])

    def test_a_verified_reexport_reports_no_failure(self):
        self.add_moved()
        report = self.run_in("sh/api-diff/run.sh", "--deny", "rust")
        self.assertIn("| facade | 0.1.0 | re-exported |", report)
        self.assertNotIn("semver requires new major version", report)
        self.assertNotIn("## Changes", report)

    def test_a_broken_reexport_reports_its_failure(self):
        self.add_moved()
        write(self.repo / "home/src/lib.rs", ITEM.replace("    pub dropped: u8,\n", ""))
        done = subprocess.run(
            ["sh/api-diff/run.sh", "--deny", "rust"], cwd=self.repo, env=self.env, capture_output=True, text=True
        )
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("| facade | 0.1.0 | break |", done.stdout)
        self.assertIn("semver requires new major version", done.stdout)
        self.assertIn("field dropped of struct Item", done.stdout)

    def test_a_failed_crate_fails_the_run(self):
        self.add_hooked()
        write(self.repo / "base/src/lib.rs", "pub fn broken(\n")
        done = subprocess.run(
            ["sh/api-diff/run.sh", "rust"], cwd=self.repo, env=self.env, capture_output=True, text=True
        )
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("pub fn broken(", done.stderr)
        self.assertNotIn("Public API diff", done.stdout)


if __name__ == "__main__":
    unittest.main()
