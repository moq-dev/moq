"""Concurrent root recipes and media entry points share one installation."""

import os
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class Install(unittest.TestCase):
    def test_overlap(self):
        (ROOT / ".tmp").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT / ".tmp") as directory:
            root = Path(directory)
            (root / "sh/js").mkdir(parents=True)
            shutil.copy(ROOT / "sh/js/install.py", root / "sh/js/install.py")
            (root / "test").mkdir()
            # Extract the setup commands from actual root and test recipes,
            # leaving lint and playback to their own suites.
            recipe_setup = (ROOT / "justfile").read_text().split("biome-fix *args:\n")[1].splitlines()[0]
            test_setup = (ROOT / "test/justfile").read_text().splitlines()
            test_setup = next(line for line in test_setup if "install.py" in line)
            (root / "justfile").write_text("biome:\n" + recipe_setup + "\n")
            (root / "test/justfile").write_text("media:\n" + test_setup + "\n")
            (root / "package.json").write_text('{"workspaces": []}')
            (root / "bun.lock").write_text("before")
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            bun = bin_dir / "bun"
            bun.write_text("""#!/usr/bin/env python3
from pathlib import Path
import sys
r = Path.cwd()
if sys.argv[1] == '--version':
    print('fixture')
else:
    with (r / 'calls').open('a') as f:
        f.write('install\\n')
    # Signal the parent while holding the install lock, then block until the
    # parent sends a byte; waiting for EOF instead can stall on macOS.
    print('ready', flush=True)
    with open(r / 'continue', 'rb') as f:
        assert f.read(1) == b'x'
    (r / 'node_modules').mkdir(exist_ok=True)
    (r / 'js/libav/dist').mkdir(parents=True, exist_ok=True)
    (r / 'js/libav/dist/libav-opus-aac-af.mjs').touch()
    (r / 'bun.lock').write_text('after')
""")
            bun.chmod(0o755)
            nix = bin_dir / "nix"
            nix.write_text("#!/bin/sh\necho /nix/store/fixture.drv\n")
            nix.chmod(0o755)
            os.mkfifo(root / "continue")
            env = {**os.environ, "PATH": str(bin_dir) + os.pathsep + os.environ["PATH"]}
            recipe = subprocess.Popen(
                ["just", "biome"], cwd=root, env=env, stdout=subprocess.PIPE, text=True, start_new_session=True
            )
            self.addCleanup(recipe.stdout.close)
            self.addCleanup(lambda: os.killpg(recipe.pid, signal.SIGKILL) if recipe.poll() is None else None)
            self.assertEqual(recipe.stdout.readline(), "ready\n")
            test = subprocess.Popen(
                ["just", "--justfile", "test/justfile", "media"],
                cwd=root,
                env=env,
                stderr=subprocess.STDOUT,
                stdout=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
            self.addCleanup(test.stdout.close)
            self.addCleanup(lambda: os.killpg(test.pid, signal.SIGKILL) if test.poll() is None else None)
            self.assertIn("install.py frozen", test.stdout.readline())
            self.assertEqual(test.stdout.readline(), "waiting for another workspace dependency install\n")
            # O_RDWR never blocks on a missing reader, and the parent keeps the
            # write end open so the byte is the only signal.
            release = os.open(root / "continue", os.O_RDWR)
            self.addCleanup(os.close, release)
            os.write(release, b"x")
            self.assertEqual(recipe.wait(timeout=60), 0)
            self.assertEqual(test.wait(timeout=60), 0)
            self.assertEqual((root / "calls").read_text(), "install\n")
            # Frozen readers reuse the post-update fingerprint as well.
            subprocess.run(["just", "--justfile", "test/justfile", "media"], cwd=root, env=env, check=True)
            self.assertEqual((root / "calls").read_text(), "install\n")

    def test_fingerprint(self):
        """Only a flake edit that changes what @moq/libav builds from reinstalls."""
        (ROOT / ".tmp").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT / ".tmp") as directory:
            root = Path(directory)
            for name in ("sh/js", "js/libav", "nix", "bin"):
                (root / name).mkdir(parents=True)
            shutil.copy(ROOT / "sh/js/install.py", root / "sh/js/install.py")
            (root / ".gitignore").write_text(".tmp/\nnode_modules/\nbin/\ncalls\nevals\nbun-version\ndist/\n")
            (root / "package.json").write_text('{"workspaces": []}')
            (root / "bun.lock").write_text("lock")
            (root / "flake.nix").write_text("rust = 1\n")
            (root / "flake.lock").write_text("emscripten = 1\nquest = 1\n")
            (root / "nix/overlay.nix").write_text("overlay")
            (root / "js/libav/package.nix").write_text("package")
            (root / "js/libav/build.ts").write_text("build")
            (root / "bun-version").write_text("1")
            bun = root / "bin/bun"
            bun.write_text("""#!/bin/sh
if [ "$1" = --version ]; then exec cat bun-version; fi
echo "$* $BUN_INSTALL_CACHE_DIR" >> calls
mkdir -p node_modules
case "$*" in *--ignore-scripts*) exit 0 ;; esac
mkdir -p node_modules js/libav/dist
touch js/libav/dist/libav-opus-aac-af.mjs
""")
            # Like the real derivation, names only the toolchain and package it builds from.
            nix = root / "bin/nix"
            nix.write_text("""#!/bin/sh
[ "$*" = "eval --raw .#moq-libav.drvPath" ] || exit 1
echo eval >> evals
echo "/nix/store/$( (grep emscripten flake.lock; cat js/libav/package.nix) | cksum | cut -d' ' -f1).drv"
""")
            bun.chmod(0o755)
            nix.chmod(0o755)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            env = {**os.environ, "PATH": str(root / "bin") + os.pathsep + os.environ["PATH"]}

            def count(name):
                path = root / name
                return len(path.read_text().splitlines()) if path.exists() else 0

            def run(*options):
                """Run install.py, returning how many installs and evaluations it caused."""
                before = count("calls"), count("evals")
                subprocess.run([sys.executable, "sh/js/install.py", "frozen", *options], cwd=root, env=env, check=True)
                return count("calls") - before[0], count("evals") - before[1]

            env.pop("BUN_INSTALL_CACHE_DIR", None)
            env["XDG_CACHE_HOME"] = str(root / "cache")
            self.assertEqual(run("--no-scripts"), (1, 0))
            self.assertIn(f"--ignore-scripts {root}/cache/bun/install/cache", (root / "calls").read_text())
            self.assertFalse((root / "js/libav/dist").exists())
            self.assertEqual(run("--no-scripts"), (0, 0))
            env["BUN_INSTALL_CACHE_DIR"] = "override"
            self.assertEqual(run(), (1, 1))
            self.assertTrue((root / "calls").read_text().strip().endswith("override"))
            self.assertEqual(run("--no-scripts"), (0, 0))
            (root / "bun.lock").write_text("other")
            self.assertEqual(run("--no-scripts"), (1, 0))
            (root / "bun.lock").write_text("lock")
            self.assertEqual(run(), (1, 0))
            self.assertEqual(run(), (0, 0))

            for name, text, expected in (
                ("flake.nix", "rust = 2\n", (0, 1)),
                ("flake.lock", "emscripten = 1\nquest = 2\n", (0, 1)),
                ("nix/overlay.nix", "changed", (0, 0)),
                ("flake.lock", "emscripten = 2\nquest = 2\n", (1, 1)),
                ("js/libav/package.nix", "changed", (1, 1)),
                ("js/libav/build.ts", "changed", (1, 1)),
                ("bun.lock", "changed", (1, 0)),
                ("bun-version", "2", (1, 0)),
            ):
                with self.subTest(name=name, text=text):
                    (root / name).write_text(text)
                    self.assertEqual(run(), expected)
                    self.assertEqual(run(), (0, 0))


if __name__ == "__main__":
    unittest.main()
