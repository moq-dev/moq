"""Unit tests for sh/rs/spawn.py: which spawns count as library code, and the list's ratchet."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "sh/rs/spawn.py"

LIB = """\
pub fn run() {
    tokio::spawn(async {});
    tokio::task::spawn_blocking(|| ());
    crate::runtime::spawn_on(&handle, async {});
    // tokio::spawn(async {}) in a comment
    let _ = "tokio::spawn(";
    let _ = r#"spawn_blocking("#;
    let _ = '{';
    handle.spawn(async {});
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod inline {
    fn f() { tokio::spawn(async { let _ = '}'; }); }
}

#[cfg(all(test, feature = "runtime"))]
mod gated {
    fn f() { tokio::spawn(async {}); }
}

#[cfg(any(test, feature = "fuzz"))]
mod fuzz {
    fn f() { tokio::spawn(async {}); }
}
"""


class SpawnTest(unittest.TestCase):
    def setUp(self):
        temporary = ROOT / ".tmp"
        temporary.mkdir(exist_ok=True)
        self.dir = tempfile.TemporaryDirectory(dir=temporary)
        self.root = Path(self.dir.name)
        files = {
            "rs/lib/Cargo.toml": "",
            "rs/lib/src/lib.rs": LIB,
            "rs/lib/src/tests.rs": "fn f() { tokio::spawn(async {}); }\n",
            "rs/lib/src/main.rs": "fn main() { tokio::spawn(async {}); }\n",
            "rs/lib/src/bin/tool.rs": "fn main() { tokio::spawn(async {}); }\n",
            "rs/lib/src/net/mod.rs": "mod helper;\nfn f() { task::spawn_local(async {}); }\n",
            "rs/lib/src/net/helper/test/case.rs": "fn f() { tokio::spawn(async {}); }\n",
            "rs/edge/Cargo.toml": "",
            "rs/edge/src/main.rs": "mod serve;\n",
            "rs/edge/src/serve.rs": "fn f() { tokio::spawn(async {}); }\n",
            "sh/rs/spawn.allow": "",
        }
        for path, text in files.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(text)

    def tearDown(self):
        self.dir.cleanup()

    def run_script(self, *args):
        return subprocess.run(
            [sys.executable, SCRIPT, "--root", self.root, *args], capture_output=True, text=True, check=False
        )

    def allow(self) -> str:
        return (self.root / "sh/rs/spawn.allow").read_text()

    def test_repo_passes(self):
        result = subprocess.run(["python3", str(SCRIPT)], cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_counts_only_library_code(self):
        self.assertEqual(self.run_script("--write").returncode, 0)
        listed = [line for line in self.allow().splitlines() if not line.startswith("#")]
        # lib.rs: the three calls and the `any(test, ...)` module; mod.rs: the imported spawn_local.
        self.assertEqual(listed, ["rs/lib/src/lib.rs 4", "rs/lib/src/net/mod.rs 1"])

    def test_a_listed_count_passes(self):
        self.run_script("--write")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_new_spawn_fails(self):
        self.run_script("--write")
        lib = self.root / "rs/lib/src/lib.rs"
        lib.write_text(lib.read_text() + "fn more() { tokio::spawn(async {}); }\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("rs/lib/src/lib.rs: 5 raw tokio spawns, 4 allowed", result.stderr)

    def test_a_converted_spawn_must_lower_its_count(self):
        self.run_script("--write")
        (self.root / "rs/lib/src/net/mod.rs").write_text("fn f() {}\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("rs/lib/src/net/mod.rs: 0 raw tokio spawns, 1 listed", result.stderr)


if __name__ == "__main__":
    unittest.main()
