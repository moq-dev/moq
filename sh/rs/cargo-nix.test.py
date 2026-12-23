"""`cargo-nix.sh` refetches every git source hash instead of trusting the committed ones."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = "git+https://example.com/dep?rev=" + "a" * 40
HASHES = "rs/crate-hashes.json"
PLAN = "rs/Cargo.nix"

# Like the real one, fetches only a source without a hash and records the
# command on the plan's second line.
CRATE2NIX = f"""#!/usr/bin/env python3
import json, sys
from pathlib import Path
plan, hashes = Path(sys.argv[5]), Path(sys.argv[7])
if Path("offline").exists():
    sys.exit("fetch failed")
known = json.loads(hashes.read_text())
known.setdefault("{SOURCE}#0.1.0", "fresh")
hashes.write_text(json.dumps(known))
plan.write_text(f"# generated\\n# -o {{plan}} -h {{hashes}}\\n{{json.dumps(known)}}\\n")
"""


class CargoNix(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name) / "repo"
        (self.repo / "rs").mkdir(parents=True)
        subprocess.run(["git", "init", "-q"], cwd=self.repo, check=True)
        (self.repo / "Cargo.lock").write_text(f'source = "{SOURCE}#{"a" * 40}"\n')
        tools = Path(temp.name) / "bin"
        tools.mkdir()
        self.crate2nix = tools / "crate2nix"
        for tool, text in ((self.crate2nix, CRATE2NIX), (tools / "nixfmt", "#!/bin/sh\n")):
            tool.write_text(text)
            tool.chmod(0o755)
        self.path = f"{tools}:{os.environ['PATH']}"
        self.commit("fresh")

    def commit(self, value):
        hashes = json.dumps({f"{SOURCE}#0.1.0": value})
        (self.repo / HASHES).write_text(hashes)
        (self.repo / PLAN).write_text(f"# generated\n# -o {PLAN} -h {HASHES}\n{hashes}\n")

    def tree(self):
        return {str(path): path.read_text() for path in self.repo.glob("rs/*")}

    def run_script(self, *args):
        return subprocess.run(
            ["bash", str(ROOT / "sh/rs/cargo-nix.sh"), *args],
            cwd=self.repo,
            env={**os.environ, "PATH": self.path, "CRATE2NIX": str(self.crate2nix)},
            capture_output=True,
            text=True,
        )

    def test_fresh_hash_passes(self):
        before = self.tree()
        for args in ([], ["--check"]):
            result = self.run_script(*args)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.tree(), before)

    def test_stale_hash_fails_check_and_fix_repairs_it(self):
        fresh = self.tree()
        self.commit("stale")
        stale = self.tree()
        result = self.run_script("--check")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(f"{HASHES} does not match", result.stderr)
        self.assertEqual(self.tree(), stale)

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.tree(), fresh)

    def test_failed_fix_leaves_the_tree(self):
        before = self.tree()
        (self.repo / "offline").touch()
        result = self.run_script()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(self.tree(), before)


if __name__ == "__main__":
    unittest.main()
