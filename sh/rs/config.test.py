"""Exercise Cargo's config inheritance without building the workspace."""

import json
import os
import shutil
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class ConfigTest(unittest.TestCase):
    def test_nested_checkout_aliases(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            outer = Path(directory)
            inner = outer / ".claude/worktrees/nested checkout"
            for checkout in (outer, inner):
                (checkout / ".cargo").mkdir(parents=True)
                shutil.copyfile(ROOT / ".cargo/config.toml", checkout / ".cargo/config.toml")
            (inner / "src").mkdir()
            (inner / "Cargo.toml").write_text(
                '[package]\nname = "moq-ffi"\nversion = "0.0.0"\nedition = "2024"\n'
                '[workspace]\n[[bin]]\nname = "moq"\npath = "src/main.rs"\n'
                "[features]\nopenh264 = []\n"
            )
            (inner / "src/main.rs").write_text(
                'fn main() { for arg in std::env::args().skip(1) { println!("{arg}"); } }\n'
            )
            env = dict(
                os.environ, CARGO_NET_OFFLINE="true", CARGO_TERM_COLOR="never", CARGO_TARGET_DIR=str(outer / "target")
            )
            # --help parses the expanded build command without compiling moq-ffi.
            result = subprocess.run(
                ["cargo", "build-ffi", "--help"], cwd=inner, env=env, capture_output=True, text=True
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("--package", result.stdout)
            # moq's separator hides duplicated alias tokens from Cargo's parser.
            for args in (["--help"], ["publish", "path with spaces", "--", "--help"]):
                with self.subTest(args=args):
                    result = subprocess.run(["cargo", "moq", *args], cwd=inner, env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(result.stdout.splitlines(), args, result.stderr)

    def test_build_ffi_script_spells_out_the_alias(self):
        alias = tomllib.loads((ROOT / ".cargo/config.toml").read_text())["alias"]["build-ffi"]
        script = ROOT / "sh/build-ffi.sh"
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            for name in ("sh", ".cargo", "bin"):
                (checkout / name).mkdir()
            shutil.copyfile(script, checkout / "sh/build-ffi.sh")
            config = checkout / ".cargo/config.toml"
            shutil.copyfile(ROOT / ".cargo/config.toml", config)
            cargo = checkout / "bin/cargo"
            cargo.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            cargo.chmod(0o755)
            env = dict(os.environ, PATH=f"{cargo.parent}{os.pathsep}{os.environ['PATH']}")

            def build(*args):
                return subprocess.run(
                    ["bash", checkout / "sh/build-ffi.sh", *args], env=env, capture_output=True, text=True
                )

            result = build("--message-format", "a b")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [*alias.split(), "--message-format", "a b"])
            # An alias the script cannot read fails rather than building something else.
            config.write_text('[alias]\nbuild-ffi = ["build", "--locked"]\n')
            self.assertNotEqual(build().returncode, 0)

    def test_macos_profiles_need_the_link(self):
        macos = tomllib.loads((ROOT / ".cargo/macos.toml").read_text())
        env = dict(os.environ, RUSTC_BOOTSTRAP="1")

        def cargo(*args, cwd):
            result = subprocess.run(["cargo", *args], cwd=cwd, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)

        # Outside the checkout, whose own link Cargo would inherit on macOS.
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            (checkout / ".cargo").mkdir()
            for name in ("config.toml", "macos.toml"):
                shutil.copyfile(ROOT / ".cargo" / name, checkout / ".cargo" / name)

            def packages():
                config = cargo("config", "get", "-Zunstable-options", "--format=json", cwd=checkout)
                return config.get("profile", {}).get("dev", {}).get("package", {})

            self.assertEqual(packages(), {})
            shutil.copyfile(ROOT / ".cargo/macos.toml", checkout / ".cargo/host.toml")
            self.assertEqual(packages(), macos["profile"]["dev"]["package"])

        # Cargo ignores a configured profile that names no package.
        members = cargo("metadata", "--no-deps", "--locked", "--format-version=1", cwd=ROOT)["packages"]
        named = macos["profile"]["dev"]["package"].keys() - {"*"}
        self.assertLessEqual(named, {package["name"] for package in members})


if __name__ == "__main__":
    unittest.main()
