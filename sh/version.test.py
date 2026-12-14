#!/usr/bin/env python3
"""Shared-minor policy and real, nonpublishing release-plz integration."""

import copy
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("shared_version", ROOT / "sh/version.py")
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)


class Versions(unittest.TestCase):
    def setUp(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=ROOT / ".tmp", prefix="version-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.env = dict(os.environ, CARGO_NET_OFFLINE="true", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        self.config = {"minor": None, "phase": None, "exemptions": {"rust": ["independent"], "npm": ["@moq/qmux"]}}
        self.write("version.json", json.dumps(self.config))
        self.write("Cargo.toml", '[workspace]\nmembers = ["rs/*"]\nresolver = "2"\n')
        self.crate(
            "shared",
            "0.21.3",
            '[dependencies]\npromoted = { path = "../promoted", version = "0.0.1", optional = true }\n'
            '[dev-dependencies]\ndev = { path = "../dev" }\n'
            "[target.'cfg(windows)'.dependencies]\n"
            'renamed = { package = "target-only", path = "../target-only", version = "0.0.1" }\n',
        )
        self.crate(
            "promoted", "0.0.1", '[build-dependencies]\ntransitive = { path = "../transitive", version = "0.0.1" }\n'
        )
        for name in ("transitive", "archive", "dev", "experiment", "target-only"):
            self.crate(name, "0.0.1")
        self.crate(
            "binary", "0.21.0", '[dependencies]\narchive = { path = "../archive", version = "0.0.1" }\n', binary=True
        )
        self.crate("independent", "0.6.0")
        self.crate("moq-ffi", "0.21.3")
        self.crate(
            "private",
            "0.1.0",
            'publish = false\n[dependencies]\nexperiment = { path = "../experiment", version = "0.0.1" }\n',
        )
        self.call("cargo", "generate-lockfile", "--offline")
        self.write("package.json", json.dumps({"private": True, "workspaces": ["js/*"]}))
        for name, value in (
            ("signals", "0.2.5"),
            ("qmux", "0.7.0"),
            ("experiment", "0.0.1"),
            ("promoted", "0.0.1"),
            ("private", "0.1.0"),
        ):
            p = {"name": f"@moq/{name}", "version": value, "scripts": {"release": "bun publish"}}
            if name == "signals":
                p["dependencies"] = {"@moq/promoted": "workspace:^"}
                p["devDependencies"] = {"@moq/experiment": "workspace:^"}
            if name == "private":
                p["private"] = True
            self.write(f"js/{name}/package.json", json.dumps(p, indent="\t") + "\n")
        self.call("bun", "install", "--lockfile-only", "--ignore-scripts")
        for ecosystem, (_, path, _) in module.WRAPPERS.items():
            value = {
                "python": '[project]\nname = "moq-rs"\nversion = "0.21.3"\ndependencies = ["moq-ffi ~= 0.21.0"]\n',
                "kotlin": "moq.version=0.21.3\n",
                "go": "0.21\n",
            }.get(ecosystem, "0.21.3\n")
            self.write(path, value)
        self.write("kt/moq/build.gradle.kts", 'val MOQ_FFI_RANGE = "[0.21.0,0.22)"\n')
        self.write(
            "uv.lock",
            'version = 1\n\n[[package]]\nname = "moq-rs"\nversion = "0.21.3"\nsource = { editable = "py/moq-rs" }\n'
            '\n[[package]]\nname = "unrelated"\nversion = "1.2.3"\n',
        )
        # A project outside the workspace that path-depends on it, and a registry crate of the same name.
        self.write("demo/bridge/Cargo.toml", '[package]\nname = "bridge"\nversion = "0.0.0"\n')
        self.write(
            "demo/bridge/Cargo.lock",
            'version = 4\n\n[[package]]\nname = "shared"\nversion = "0.21.3"\ndependencies = []\n'
            '\n[[package]]\nname = "promoted"\nversion = "0.0.1"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n',
        )
        self.call("git", "init", "-q")
        self.call("git", "config", "user.name", "Fixture")
        self.call("git", "config", "user.email", "fixture@example.com")
        self.call("git", "config", "commit.gpgsign", "false")
        self.commit("chore: fixture")

    def write(self, path, content):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def call(self, *args, cwd=None, ok=True):
        result = subprocess.run(args, cwd=cwd or self.root, env=self.env, capture_output=True, text=True)
        if ok:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def commit(self, message):
        self.call("git", "add", ".")
        self.call("git", "commit", "-qm", message)

    def crate(self, name, value, extra="", binary=False):
        self.write(
            f"rs/{name}/Cargo.toml", f'[package]\nname = "{name}"\nversion = "{value}"\nedition = "2024"\n{extra}'
        )
        self.write(
            f"rs/{name}/src/{'main' if binary else 'lib'}.rs", "fn main() {}\n" if binary else "pub fn original() {}\n"
        )

    def check(self, ok=True):
        return self.call(sys.executable, str(ROOT / "sh/version.py"), "--root", str(self.root), ok=ok)

    def group_cut(self, group, target, ok=True):
        args = (sys.executable, str(ROOT / "sh/version.py"), "--root", str(self.root), "--group", group, target)
        return self.call(*args, ok=ok)

    def cut(self, ok=True):
        return self.call(sys.executable, str(ROOT / "sh/version.py"), "--root", str(self.root), "0.22.0", ok=ok)

    def snapshot(self):
        return {
            str(p.relative_to(self.root)): p.read_bytes()
            for p in self.root.rglob("*")
            if p.is_file() and not set(p.relative_to(self.root).parts) & {".git", ".tmp", "node_modules"}
        }

    def test_sync_locks(self):
        self.write("Cargo.toml", '[workspace]\nmembers = ["rs/*", "rs/shared/macros"]\nresolver = "2"\n')
        self.write(
            "rs/shared/macros/Cargo.toml",
            '[package]\nname = "shared-macros"\nversion = "0.4.2"\npublish = false\n',
        )
        self.write("rs/shared/macros/src/lib.rs", "")
        self.call("cargo", "generate-lockfile", "--offline")
        self.write("verify/Cargo.toml", "[workspace]\n")
        self.write(
            "verify/Cargo.lock",
            'version = 4\n\n[[package]]\nname = "shared-macros"\nversion = "0.4.1"\n'
            '\n[[package]]\nname = "promoted"\nversion = "0.0.0"\n',
        )
        self.commit("chore: stale standalone locks")
        bridge = "demo/bridge/Cargo.lock"
        self.write(bridge, (self.root / bridge).read_text().replace("0.21.3", "0.21.2").replace("0.0.1", "0.0.0"))
        expected = self.snapshot()
        expected[bridge] = expected[bridge].replace(b"0.21.2", b"0.21.3")
        expected["verify/Cargo.lock"] = (
            expected["verify/Cargo.lock"].replace(b"0.4.1", b"0.4.2").replace(b"0.0.0", b"0.0.1")
        )
        for _ in range(2):
            self.call(sys.executable, str(ROOT / "sh/version.py"), "--root", str(self.root), "sync-locks")
            self.assertEqual(self.snapshot(), expected)

    def test_disabled_before_cut_and_invalid_marker_fails(self):
        self.assertIn("disabled", self.check().stdout)
        # Disabled enforcement does not require Cargo, the lockfiles, or packages.
        (self.root / "Cargo.toml").unlink()
        self.assertIn("disabled", self.check().stdout)
        for value in ("", "0.22.0", "0.0", "0.022"):
            self.write("version.json", json.dumps({**self.config, "minor": value}))
            self.assertNotEqual(self.check(ok=False).returncode, 0)
        for value in ("additive", "breaking"):
            self.write("version.json", json.dumps({**self.config, "phase": value}))
            self.assertIn("disabled", self.check().stdout)
        for value in ("", "Additive", "api", "wire"):
            self.write("version.json", json.dumps({**self.config, "phase": value}))
            self.assertNotEqual(self.check(ok=False).returncode, 0)

    def test_cut_stamps_only_unreleased_entries(self):
        intro = "# Changelog\n\n## [Unreleased]\n\n"
        entries = "### Added\n\n- New feature\n"
        history = "\n## [0.21.2](https://example.org/compare) - 2026-01-01\n\n- Published\n"
        headed = intro + entries + "\n## [0.22.0] - 2026-02-01\n"
        self.write("rs/shared/CHANGELOG.md", intro + entries + history)
        self.write("rs/promoted/CHANGELOG.md", intro + entries)
        self.write("rs/transitive/CHANGELOG.md", headed)
        self.write("rs/binary/CHANGELOG.md", intro + history)
        self.cut()
        link = "https://github.com/moq-dev/moq/compare/shared-v0.21.2...shared-v0.22.0"
        shared = (self.root / "rs/shared/CHANGELOG.md").read_text()
        heading = shared.splitlines()[4]
        self.assertRegex(heading, r" - \d{4}-\d{2}-\d{2}$")
        date = heading[-10:]
        self.assertEqual(shared, intro + f"## [0.22.0]({link}) - {date}\n\n" + entries + history)
        self.assertEqual(
            (self.root / "rs/promoted/CHANGELOG.md").read_text(), intro + f"## [0.22.0] - {date}\n\n" + entries
        )
        self.assertEqual((self.root / "rs/transitive/CHANGELOG.md").read_text(), headed)
        self.assertEqual((self.root / "rs/binary/CHANGELOG.md").read_text(), intro + history)

    def test_cut_promotes_only_published_library_dependencies_and_preserves_exemptions(self):
        before = self.snapshot()
        self.cut()
        self.check()
        packages = {p.key: p.current for p in module.packages(self.root)}
        for name in ("shared", "promoted", "transitive", "binary", "target-only"):
            self.assertEqual(packages["rust", name], "0.22.0")
        for name in ("archive", "dev", "experiment"):
            self.assertEqual(packages["rust", name], "0.0.1")
        self.assertEqual(packages["rust", "independent"], "0.6.0")
        self.assertNotIn(("rust", "private"), packages)
        for name in ("signals", "promoted"):
            self.assertEqual(packages["npm", f"@moq/{name}"], "0.22.0")
        for name in ("qmux", "experiment", "private"):
            path = f"js/{name}/package.json"
            self.assertEqual((self.root / path).read_bytes(), before[path])
        for ecosystem in module.WRAPPERS:
            self.assertEqual(packages[ecosystem, module.WRAPPERS[ecosystem][0]], "0.22.0")
        self.assertEqual((self.root / "go/wrapper/VERSION").read_text(), "0.22\n")
        self.assertIn('version = "0.22.0", optional = true', (self.root / "rs/shared/Cargo.toml").read_text())
        lock = tomllib.loads((self.root / "Cargo.lock").read_text())
        self.assertEqual(next(p["version"] for p in lock["package"] if p["name"] == "promoted"), "0.22.0")
        # No real changelogs exist in this fixture. set-version must not require
        # them, or create release sections or rewrite published history.
        self.assertFalse(list((self.root / "rs").glob("*/CHANGELOG.md")))
        bun_before = json.loads(
            self.call(
                "bun", "-e", "console.log(JSON.stringify(Bun.JSON5.parse(await Bun.file('bun.lock').text())))"
            ).stdout
        )
        self.call("bun", "install", "--lockfile-only", "--ignore-scripts", "--frozen-lockfile")
        bun_after = json.loads(
            self.call(
                "bun", "-e", "console.log(JSON.stringify(Bun.JSON5.parse(await Bun.file('bun.lock').text())))"
            ).stdout
        )
        self.assertEqual(bun_before, bun_after)
        self.assertIn('name = "unrelated"\nversion = "1.2.3"', (self.root / "uv.lock").read_text())
        self.assertEqual(json.loads((self.root / "version.json").read_text())["minor"], "0.22")
        self.assertIn('"rust": ["independent"]', (self.root / "version.json").read_text())
        bridge = (self.root / "demo/bridge/Cargo.lock").read_text()
        self.assertIn('name = "shared"\nversion = "0.22.0"\n', bridge)
        self.assertIn('name = "promoted"\nversion = "0.0.1"\nsource', bridge)

    def test_check_reports_each_ecosystem_mismatch_promotion_and_stale_exemption(self):
        self.cut()
        pristine = self.snapshot()
        for ecosystem, (_, path, pattern) in module.WRAPPERS.items():
            with self.subTest(ecosystem=ecosystem):
                self.write(
                    path, module.replace(pristine[path].decode(), pattern, "0.21" if ecosystem == "go" else "0.21.0")
                )
                self.assertIn("must join 0.22.x", self.check(ok=False).stderr)
                (self.root / path).write_bytes(pristine[path])
        for ecosystem, path in (
            ("rust", "rs/shared/Cargo.toml"),
            ("npm", "js/signals/package.json"),
            ("rust", "rs/promoted/Cargo.toml"),
            ("npm", "js/promoted/package.json"),
        ):
            with self.subTest(ecosystem=ecosystem, path=path):
                self.write(path, pristine[path].decode().replace("0.22.0", "0.0.1" if "promoted" in path else "0.21.1"))
                result = self.check(ok=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("must join 0.22.x", result.stderr)
                (self.root / path).write_bytes(pristine[path])
        for ecosystem in ("rust", "npm"):
            config = copy.deepcopy(json.loads((self.root / "version.json").read_text()))
            config["exemptions"][ecosystem].append("removed")
            self.write("version.json", json.dumps(config))
            self.assertIn("exemptions name missing", self.check(ok=False).stderr)
            (self.root / "version.json").write_bytes(pristine["version.json"])

    def test_independent_patches_and_lock_consistency(self):
        self.cut()
        for path, old, new in (
            ("rs/shared/Cargo.toml", 'version = "0.22.0"', 'version = "0.22.3"'),
            ("js/signals/package.json", "0.22.0", "0.22.7"),
        ):
            text = (self.root / path).read_text()
            self.write(path, text.replace(old, new, 1))
        signals = next(p for p in module.packages(self.root) if p.key == ("npm", "@moq/signals"))
        path, pattern = module.lock_pattern(signals, self.root)
        self.write(path, module.replace((self.root / path).read_text(), pattern, "0.22.7"))
        self.call("cargo", "generate-lockfile", "--offline")
        self.check()
        for path in ("bun.lock", "uv.lock"):
            text = (self.root / path).read_text()
            self.write(path, text.replace("0.22.", "0.21.", 1))
            self.assertIn("lockfile version differs", self.check(ok=False).stderr)
            self.write(path, text)

    def test_native_pin_tracks_shared_minor(self):
        self.write("cpp/moq/FFI_VERSION", "0.21.3\n")
        self.write("cpp/moq/FFI_SHA256.json", '{"old": "hash"}\n')
        self.cut()
        self.assertEqual((self.root / "cpp/moq/FFI_VERSION").read_text(), "")
        self.assertEqual(json.loads((self.root / "cpp/moq/FFI_SHA256.json").read_text()), {})
        self.write("cpp/moq/FFI_VERSION", "0.22.3\n")
        self.check()
        self.write("cpp/moq/FFI_VERSION", "0.21.3\n")
        self.assertIn("FFI_VERSION", self.check(ok=False).stderr)

    def test_ffi_constraints_advance_and_reject_stale_ranges(self):
        self.cut()
        for path, pattern, template in module.FFI_REQUIREMENTS:
            with self.subTest(path=path):
                text = (self.root / path).read_text()
                self.assertEqual(module.captured(text, pattern), template.format(version="0.22.0", next_minor=23))
                for floor, upper in (("0.21.0", 22), ("0.23.0", 24)):
                    self.write(path, module.replace(text, pattern, template.format(version=floor, next_minor=upper)))
                    self.assertIn("FFI requirement", self.check(ok=False).stderr)
                self.write(path, text)
        self.write(
            "rs/moq-ffi/Cargo.toml", (self.root / "rs/moq-ffi/Cargo.toml").read_text().replace("0.22.0", "0.22.3")
        )
        for path, pattern, template in module.FFI_REQUIREMENTS:
            self.write(
                path,
                module.replace(
                    (self.root / path).read_text(), pattern, template.format(version="0.22.2", next_minor=23)
                ),
            )
        self.call("cargo", "generate-lockfile", "--offline")
        self.check()

    def test_cut_refuses_bad_targets_and_restores_partial_external_failure(self):
        before = self.snapshot()
        for target in ("0.22", "0.22.1", "1.0.0", "0.0.0", "0.20.0", "0.022.0", "0.22.0-wip"):
            result = self.call(sys.executable, str(ROOT / "sh/version.py"), "--root", str(self.root), target, ok=False)
            self.assertNotEqual(result.returncode, 0, target)
            self.assertEqual(self.snapshot(), before)
        # release-plz can fail after editing some manifests. Keep every caller
        # edit and leave the activation marker disabled on that failure.
        binary = self.root / ".tmp/bin/release-plz"
        self.write(
            ".tmp/bin/release-plz", "#!/bin/sh\nprintf broken > Cargo.toml\nprintf broken > Cargo.lock\nexit 1\n"
        )
        binary.chmod(0o755)
        self.env["PATH"] = f"{binary.parent}:{self.env['PATH']}"
        result = self.cut(ok=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.snapshot(), before)

    def test_release_plz_keeps_manual_cut_despite_breaking_commits(self):
        # update is the version/changelog engine used by release-pr. Local
        # registry manifests exercise it without credentials, publishing, or a forge.
        self.write(".release-plz.toml", (ROOT / ".release-plz.toml").read_text())
        # A breaking bump from this baseline would be 0.20.0, so a recomputed
        # version cannot accidentally satisfy the hand-set 0.22.0 assertion.
        self.write("rs/shared/Cargo.toml", (self.root / "rs/shared/Cargo.toml").read_text().replace("0.21.3", "0.19.3"))
        self.call("cargo", "generate-lockfile", "--offline")
        for p in module.packages(self.root):
            if p.ecosystem == "rust":
                self.write(
                    p.path.parent / "CHANGELOG.md", f"# Changelog\n\n## [Unreleased]\n\n## [{p.current}] - 2026-01-01\n"
                )
                self.call("git", "tag", f"{p.name}-v{p.current}")
        self.commit("chore: release baseline")
        registry = self.root / ".tmp/registry"
        shutil.copytree(self.root / "rs", registry / "rs")
        shutil.copy(self.root / "Cargo.toml", registry / "Cargo.toml")
        self.write("rs/shared/src/lib.rs", "pub fn replacement() {}\n")
        self.commit("feat!: replace the public API")
        changelogs = {p: p.read_bytes() for p in (self.root / "rs").glob("*/CHANGELOG.md")}
        self.cut()
        for path, original in changelogs.items():
            self.assertEqual(path.read_bytes(), original)
        self.commit("chore: shared minor cut")
        self.write("rs/shared/src/lib.rs", "pub fn replacement_after_cut() {}\n")
        self.commit("feat!: break the public API after the cut")
        result = self.call(
            "release-plz",
            "update",
            "--registry-manifest-path",
            str(registry / "Cargo.toml"),
            "--repo-url",
            "https://github.com/moq-dev/moq",
        )
        self.assertIn("shared`: 0.19.3 -> 0.22.0", result.stdout)
        self.check()
        self.assertIn("## [0.22.0]", (self.root / "rs/shared/CHANGELOG.md").read_text())
        # Unchanged published members also retain the cut; exempt packages keep
        # independent versioning instead of being coupled by version_group.
        self.assertEqual(
            tomllib.loads((self.root / "rs/binary/Cargo.toml").read_text())["package"]["version"], "0.22.0"
        )

    def grouped(self, extra=""):
        """Group `independent` with a new `grouped` crate, listing neither as a named exemption."""
        self.crate("grouped", "0.6.2", extra)
        self.call("cargo", "generate-lockfile", "--offline")
        groups = {"rust": {"pair": ["independent", "grouped"]}}
        self.config = {**self.config, "exemptions": {**self.config["exemptions"], "rust": []}, "groups": groups}
        self.write("version.json", json.dumps(self.config))
        return groups

    def test_groups_share_a_minor_with_independent_patches(self):
        groups = self.grouped()
        # Groups are enforced even before the shared minor is.
        output = self.check().stdout
        self.assertIn("pair each share a minor", output)
        self.assertIn("disabled", output)
        self.crate("grouped", "0.7.0")
        self.assertIn("must share a minor", self.check(ok=False).stderr)
        # Members are listed once, exist, and are published; groups are Rust-only.
        duplicate = {**self.config, "exemptions": {"rust": ["grouped"], "npm": ["@moq/qmux"]}}
        self.write("version.json", json.dumps(duplicate))
        self.assertIn("drop ['grouped'] from exemptions.rust", self.check(ok=False).stderr)
        for groups, error in (
            ({"rust": {"pair": []}}, "has no members"),
            ({"rust": {"pair": ["independent", "missing"]}}, "missing or unpublished"),
            ({"rust": {"pair": ["independent", "private"]}}, "missing or unpublished"),
            ({"rust": {"a": ["independent"], "b": ["independent"]}}, "more than one version group"),
            ({"npm": {"pair": ["@moq/qmux"]}}, "only rust"),
        ):
            self.write("version.json", json.dumps({**self.config, "groups": groups}))
            self.assertIn(error, self.check(ok=False).stderr)

    def test_shared_cut_leaves_group_members_off_the_shared_minor(self):
        # A shared crate depending on a group member does not promote it.
        self.crate("shared", "0.21.3", '[dependencies]\ngrouped = { path = "../grouped", version = "0.6.0" }\n')
        self.grouped()
        self.write("demo/bridge/Cargo.lock", 'version = 4\n\n[[package]]\nname = "grouped"\nversion = "0.6.2"\n')
        self.commit("chore: group")
        self.cut()
        self.check()
        packages = {p.key: p.current for p in module.packages(self.root)}
        self.assertEqual(packages["rust", "shared"], "0.22.0")
        self.assertEqual((packages["rust", "independent"], packages["rust", "grouped"]), ("0.6.0", "0.6.2"))
        self.assertIn('name = "grouped"\nversion = "0.6.2"', (self.root / "demo/bridge/Cargo.lock").read_text())
        # The cut records the config as written, without expanding groups into exemptions.
        self.assertEqual(json.loads((self.root / "version.json").read_text()), {**self.config, "minor": "0.22"})
        # With the shared minor active, a group cut still moves only the group and its requirements.
        self.group_cut("pair", "0.7.0")
        packages = {p.key: p.current for p in module.packages(self.root)}
        self.assertEqual((packages["rust", "independent"], packages["rust", "grouped"]), ("0.7.0", "0.7.0"))
        self.assertEqual(packages["rust", "shared"], "0.22.0")
        self.assertIn('version = "0.7.0"', (self.root / "rs/shared/Cargo.toml").read_text())
        self.assertIn('name = "grouped"\nversion = "0.7.0"', (self.root / "demo/bridge/Cargo.lock").read_text())

    def test_group_cut_sets_every_member_and_keeps_changelogs(self):
        self.grouped('[dependencies]\nindependent = { path = "../independent", version = "0.6.0" }\n')
        changelog = "# Changelog\n\n## [Unreleased]\n\n## [0.6.0] - 2026-01-01\n"
        self.write("rs/independent/CHANGELOG.md", changelog)
        self.write(
            "demo/bridge/Cargo.lock",
            'version = 4\n\n[[package]]\nname = "grouped"\nversion = "0.6.2"\n'
            '\n[[package]]\nname = "independent"\nversion = "0.6.0"\n',
        )
        self.commit("chore: group")
        for target in ("0.6.0", "0.5.0", "0.7.1"):
            self.assertNotEqual(self.group_cut("pair", target, ok=False).returncode, 0)
        self.assertNotEqual(self.group_cut("missing", "0.7.0", ok=False).returncode, 0)
        self.group_cut("pair", "0.7.0")
        for name in ("independent", "grouped"):
            manifest = tomllib.loads((self.root / f"rs/{name}/Cargo.toml").read_text())
            self.assertEqual(manifest["package"]["version"], "0.7.0")
        self.assertIn('version = "0.7.0"', (self.root / "rs/grouped/Cargo.toml").read_text().split("[dependencies]")[1])
        self.assertEqual((self.root / "rs/independent/CHANGELOG.md").read_text(), changelog)
        self.assertFalse((self.root / "rs/grouped/CHANGELOG.md").exists())
        bridge = (self.root / "demo/bridge/Cargo.lock").read_text()
        for name in ("independent", "grouped"):
            self.assertIn(f'name = "{name}"\nversion = "0.7.0"\n', bridge)
        # Other crates keep their versions.
        shared = tomllib.loads((self.root / "rs/shared/Cargo.toml").read_text())
        self.assertEqual(shared["package"]["version"], "0.21.3")
        # A drifted group catches up to its newest member, which keeps its patch.
        self.crate("grouped", "0.8.3", '[dependencies]\nindependent = { path = "../independent", version = "0.7.0" }\n')
        self.call("cargo", "update", "--offline", "-p", "grouped")
        self.commit("feat!: grouped breaks alone")
        self.assertIn("must share a minor", self.check(ok=False).stderr)
        self.group_cut("pair", "0.8.0")
        for name, expected in (("independent", "0.8.0"), ("grouped", "0.8.3")):
            manifest = tomllib.loads((self.root / f"rs/{name}/Cargo.toml").read_text())
            self.assertEqual(manifest["package"]["version"], expected)
        self.check()

    def test_drifted_groups_repair_one_at_a_time_in_either_order(self):
        # Two groups whose minors both differ: pair (independent 0.6.0, grouped 0.7.1)
        # and duo (left 0.3.0, right 0.4.1), each also locked by a standalone project.
        self.grouped()
        self.crate("grouped", "0.7.1")
        self.crate("left", "0.3.0")
        self.crate("right", "0.4.1")
        self.call("cargo", "generate-lockfile", "--offline")
        self.config["groups"]["rust"]["duo"] = ["left", "right"]
        self.write("version.json", json.dumps(self.config))
        self.write(
            "demo/bridge/Cargo.lock",
            'version = 4\n\n[[package]]\nname = "independent"\nversion = "0.6.0"\n'
            '\n[[package]]\nname = "left"\nversion = "0.3.0"\n',
        )
        self.commit("chore: two drifted groups")
        drifted = self.snapshot()
        stderr = self.check(ok=False).stderr
        self.assertIn("version group pair: members must share a minor", stderr)
        self.assertIn("version group duo: members must share a minor", stderr)
        # A repair still refuses and rolls back when an unrelated check fails.
        self.write("version.json", json.dumps({**self.config, "phase": "bogus"}))
        self.assertIn("invalid phase", self.group_cut("pair", "0.7.0", ok=False).stderr)
        self.assertEqual(self.snapshot(), {**drifted, "version.json": (self.root / "version.json").read_bytes()})
        # An empty group is a misconfiguration, not drift a repair may hold.
        empty = {**self.config, "groups": {"rust": {**self.config["groups"]["rust"], "none": []}}}
        self.write("version.json", json.dumps(empty))
        result = self.group_cut("pair", "0.7.0", ok=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("version group none: has no members", result.stderr)
        self.assertEqual(self.snapshot(), {**drifted, "version.json": (self.root / "version.json").read_bytes()})
        self.write("version.json", json.dumps(self.config))
        repairs = {"pair": "0.7.0", "duo": "0.4.0"}
        before = {g: self.member_versions(g) for g in repairs}
        after = {
            "pair": {"independent": ("0.7.0", "0.7.0"), "grouped": ("0.7.1", None)},
            "duo": {"left": ("0.4.0", "0.4.0"), "right": ("0.4.1", None)},
        }
        for first, second in (("pair", "duo"), ("duo", "pair")):
            with self.subTest(first=first):
                self.call("git", "reset", "-q", "--hard")
                self.call("git", "clean", "-fdq")
                self.assertEqual(self.snapshot(), drifted)
                result = self.group_cut(first, repairs[first])
                self.assertIn(f"version group {second}: members must share a minor", result.stderr)
                # The repair moves only its own group's manifests and lock entries.
                self.assertEqual(self.member_versions(first), after[first])
                self.assertEqual(self.member_versions(second), before[second])
                # Plain checks still reject the remaining group, and only it.
                stderr = self.check(ok=False).stderr
                self.assertIn(f"version group {second}: members must share a minor", stderr)
                self.assertNotIn(f"version group {first}:", stderr)
                # Drift is held only while the group's versions are exactly as found.
                metadata = module.cargo_metadata(self.root)
                versions = module.published_versions(metadata)
                held = {n: versions[n] for n in self.config["groups"]["rust"][second]}
                module.check_groups(self.config, metadata, {second: held})
                moved = {**held, next(iter(held)): "0.1.0"}
                with self.assertRaisesRegex(ValueError, f"version group {second}: members must share"):
                    module.check_groups(self.config, metadata, {second: moved})
                self.group_cut(second, repairs[second])
                self.assertEqual({g: self.member_versions(g) for g in repairs}, after)
                self.assertIn("duo, pair each share a minor", self.check().stdout)
                self.assertEqual((self.root / "rs/shared/Cargo.toml").read_bytes(), drifted["rs/shared/Cargo.toml"])

    def member_versions(self, group):
        """Each member's manifest version (matching Cargo.lock) and standalone lock entry, if any."""
        lock = {p["name"]: p["version"] for p in tomllib.loads((self.root / "Cargo.lock").read_text())["package"]}
        bridge = {
            p["name"]: p["version"]
            for p in tomllib.loads((self.root / "demo/bridge/Cargo.lock").read_text())["package"]
        }
        result = {}
        for name in self.config["groups"]["rust"][group]:
            manifest = tomllib.loads((self.root / f"rs/{name}/Cargo.toml").read_text())["package"]["version"]
            self.assertEqual(lock[name], manifest)
            result[name] = (manifest, bridge.get(name))
        return result


if __name__ == "__main__":
    unittest.main()
