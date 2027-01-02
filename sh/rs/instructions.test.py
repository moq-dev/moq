"""The benchmark cache must keep dependencies and discard every workspace unit."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("instructions.sh").resolve()


class InstructionsTest(unittest.TestCase):
    def test_trim_by_unit_hash(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "my-crate"\nversion = "1.0.0"\n[lib]\npath = "lib.rs"\n'
            )
            (root / "lib.rs").touch()
            subprocess.run(["cargo", "generate-lockfile"], cwd=root, check=True)
            built = root / "instructions/release"

            def unit(package, hash_id):
                paths = [
                    built / f".fingerprint/{package}-{hash_id}/invoked.timestamp",
                    built / f"build/{package}-{hash_id}/output",
                    built / f"deps/log-{hash_id}",
                    built / f"deps/liblog-{hash_id}.rlib",
                    built / f"deps/log-{hash_id}.d",
                ]
                for path in paths:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.touch()
                return paths

            dropped = unit("my-crate", "aaa") + unit("my-crate", "bbb")
            kept = unit("log", "ccc")
            for status in (0, 1):
                result = subprocess.run(
                    ["bash", SCRIPT, "trim"],
                    cwd=root,
                    env=dict(os.environ, CARGO_TARGET_DIR=directory),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual([p for p in dropped if p.exists()], [])
                self.assertEqual([p for p in kept if not p.exists()], [])


if __name__ == "__main__":
    unittest.main()
