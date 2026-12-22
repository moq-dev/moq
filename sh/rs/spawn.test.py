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
    // tokio::spawn(async {}) in a comment
    let _ = "tokio::spawn(";
    let _ = r#"spawn_blocking("#;
    let _ = '{';
    self.handle.spawn(async {});
    crate::ffi::runtime().spawn_blocking(|| ());
    RUNTIME.spawn(async {});
    pool.spawn(async {});
    crate::runtime::Spawner::current().spawn(async {});
    Detached::spawn(async {});
    command.spawn();
}

#[cfg(test)]
#[allow(dead_code, reason = "a ] in a string")]
mod attributed {
    fn f() { tokio::spawn(async {}); }
}

#[cfg(test)]
impl Thing {
    fn f() { tokio::spawn(async {}); }
}

#[cfg(test)]
pub(crate) async fn helper<T>(io: T)
where
    T: Send,
{
    tokio::spawn(async {});
}

pub fn statement() {
    #[cfg(test)]
    tokio::spawn(async { let _ = (1, 2); });
    let gated = Thing {
        #[cfg(test)]
        field: 1,
        other: tokio::spawn(async {}),
    };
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
            # A set's children count, a handle spawn that both matches see counts once, and a
            # thread builder's spawn on a call result does not.
            "rs/lib/src/set.rs": (
                "fn f(mut tasks: JoinSet<()>) {\n"
                "    tasks.spawn(async {});\n"
                "    tasks.spawn_local_on(async {}, &local);\n"
                "    self.handle.spawn_blocking_on(f, &handle);\n"
                "    Builder::new().spawn(f);\n"
                "}\n"
            ),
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
        # lib.rs: the two calls, the six runtime-handle and helper calls, the field after a gated one,
        # and the `any(test, ...)` module; mod.rs: the imported spawn_local; set.rs: three children.
        self.assertEqual(listed, ["rs/lib/src/lib.rs 10", "rs/lib/src/net/mod.rs 1", "rs/lib/src/set.rs 3"])

    def write_reasons(self):
        self.run_script("--write")
        allow = self.root / "sh/rs/spawn.allow"
        lines = [line if line.startswith("#") else f"{line} why it stays" for line in allow.read_text().splitlines()]
        allow.write_text("\n".join(lines) + "\n")

    def test_a_listed_count_passes(self):
        self.write_reasons()
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_entry_without_a_reason_fails(self):
        self.run_script("--write")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("rs/lib/src/lib.rs: listed without a reason", result.stderr)

    def test_write_keeps_reasons(self):
        self.write_reasons()
        (self.root / "rs/lib/src/net/mod.rs").write_text("fn f() { spawn_blocking(|| ()); spawn_local(async {}); }\n")
        self.run_script("--write")
        self.assertIn("rs/lib/src/net/mod.rs 2 why it stays\n", self.allow())

    def test_a_new_spawn_fails(self):
        self.write_reasons()
        lib = self.root / "rs/lib/src/lib.rs"
        lib.write_text(lib.read_text() + "fn more() { tokio::spawn(async {}); }\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("rs/lib/src/lib.rs: 11 raw tokio spawns, 10 allowed", result.stderr)

    def test_a_converted_spawn_must_lower_its_count(self):
        self.write_reasons()
        (self.root / "rs/lib/src/net/mod.rs").write_text("fn f() {}\n")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("rs/lib/src/net/mod.rs: 0 raw tokio spawns, 1 listed", result.stderr)


if __name__ == "__main__":
    unittest.main()
