"""Exercise discovery and lock repair in a checkout with no registry dependencies."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class StandaloneLocksTest(unittest.TestCase):
    def test_path_dependency_change(self):
        xtask = subprocess.check_output(["sh/xtask"], cwd=ROOT, text=True).strip()
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            env = dict(os.environ, CARGO_NET_OFFLINE="true")

            def locks(*args, check=True):
                return subprocess.run([xtask, "jobs", "standalone-locks", *args], cwd=repo, env=env, check=check)

            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            # Neither the tracked root nor an untracked lock has a manifest.
            (repo / "Cargo.lock").touch()
            (repo / "ignored").mkdir()
            (repo / "ignored/Cargo.lock").touch()
            subprocess.run(["git", "add", "Cargo.lock"], cwd=repo, check=True)
            shared = repo / "shared"
            (shared / "src").mkdir(parents=True)
            (shared / "src/lib.rs").touch()
            manifest = shared / "Cargo.toml"
            manifest.write_text('[package]\nname = "shared"\nversion = "1.0.0"\nedition = "2024"\n')
            tracked = []
            for path in ("bench", "another/new workspace"):
                crate = repo / path
                (crate / "src").mkdir(parents=True)
                (crate / "src/lib.rs").touch()
                (crate / "Cargo.toml").write_text(
                    '[workspace]\n[package]\nname = "consumer"\nversion = "1.0.0"\nedition = "2024"\n'
                    f'[dependencies]\nshared = {{ path = "{os.path.relpath(shared, crate)}" }}\n'
                )
                subprocess.run(["cargo", "generate-lockfile"], cwd=crate, env=env, check=True)
                lock = crate / "Cargo.lock"
                subprocess.run(["git", "add", "-f", lock], cwd=repo, check=True)
                tracked.append(lock)

            locks("--check")
            before = [lock.read_bytes() for lock in tracked]
            manifest.write_text(manifest.read_text().replace("1.0.0", "1.1.0"))
            self.assertNotEqual(locks("--check", check=False).returncode, 0)
            self.assertEqual([lock.read_bytes() for lock in tracked], before)
            locks()
            for lock in tracked:
                self.assertIn('version = "1.1.0"', lock.read_text())
            locks("--check")


if __name__ == "__main__":
    unittest.main()
