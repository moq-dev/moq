"""Unit tests for sh/rs/interval.py: which interval timers count, and the list's ratchet."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "sh/rs/interval.py"

LIB = """\
pub fn run() {
    kio::clock::interval(PERIOD);
    kio::clock::interval_at(start, PERIOD);
    tokio::time::interval(PERIOD);
    ::tokio::time::interval_at(start, PERIOD);
    clock::interval(PERIOD);
    time::interval_at(start, PERIOD);
    // kio::clock::interval(PERIOD) in a comment
    let _ = "kio::clock::interval(";
    let _ = r#"tokio::time::interval("#;
    track.interval();
    self.clock.interval(PERIOD);
    ping_interval(PERIOD);
    transport::interval(PERIOD);
    interval(PERIOD);
    kio::clock::sleep(PERIOD);
}

pub fn interval(period: Duration) {}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod inline {
    fn f() { kio::clock::interval(PERIOD); }
}
"""

TIMER = "fn f() { kio::clock::interval(PERIOD); }\n"


class IntervalTest(unittest.TestCase):
    def setUp(self):
        temporary = ROOT / ".tmp"
        temporary.mkdir(exist_ok=True)
        self.dir = tempfile.TemporaryDirectory(dir=temporary)
        self.addCleanup(self.dir.cleanup)
        self.root = Path(self.dir.name)
        self.write("rs/lib/Cargo.toml", "")
        self.write("rs/lib/src/lib.rs", LIB)
        self.write("sh/rs/interval.allow", "")

    def write(self, path: str, text: str):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def run_script(self, *args):
        return subprocess.run(
            [sys.executable, SCRIPT, "--root", self.root, *args], capture_output=True, text=True, check=False
        )

    def listed(self) -> list[str]:
        self.assertEqual(self.run_script("--write").returncode, 0)
        lines = (self.root / "sh/rs/interval.allow").read_text().splitlines()
        return [line for line in lines if not line.startswith("#")]

    def test_repo_passes(self):
        result = subprocess.run([sys.executable, SCRIPT], cwd=ROOT, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_counts_paths_and_not_methods_or_literals(self):
        self.assertEqual(self.listed(), ["rs/lib/src/lib.rs 6"])

    def test_ignores_tests_and_binaries(self):
        for path in ("tests.rs", "main.rs", "bin/tool.rs", "net/test.rs", "net/tests/case.rs"):
            self.write(f"rs/lib/src/{path}", TIMER)
        self.write("rs/edge/Cargo.toml", "")
        self.write("rs/edge/src/main.rs", TIMER)
        self.write("rs/lib/benches/bench.rs", TIMER)
        self.assertEqual(self.listed(), ["rs/lib/src/lib.rs 6"])

    def test_counts_imported_names(self):
        call = "fn f() { interval(PERIOD); interval_at(start, PERIOD); }\n"
        cases = {
            "use kio::clock::interval;\n" + call: 1,
            "use kio::clock::{Instant, interval, interval_at};\n" + call: 2,
            "use tokio::{sync::{mpsc, oneshot}, time::{self, interval_at}};\n" + call: 1,
            "use tokio::time::*;\n" + call: 2,
            "use kio::clock::interval as every;\nfn f() { every(PERIOD); }\n": 1,
            "use tokio::time as host;\nfn f() { host::interval(PERIOD); }\n": 1,
            "use tokio::time::{self as host};\nfn f() { host::interval(PERIOD); }\n": 1,
            "use crate::catalog::interval;\n" + call: 0,
            "use kio::clock::Interval;\n" + call: 0,
        }
        for text, count in cases.items():
            with self.subTest(text):
                self.write("rs/lib/src/lib.rs", text)
                self.assertEqual(self.listed(), [f"rs/lib/src/lib.rs {count}"] if count else [])

    def test_the_list_holds_the_count(self):
        for listed, error in {
            "rs/lib/src/lib.rs 6 why": None,
            "rs/lib/src/lib.rs 6": "listed without a reason",
            "rs/lib/src/lib.rs 5 why": "6 interval timers, 5 allowed",
            "rs/lib/src/lib.rs 7 why": "6 interval timers, 7 listed: lower its count",
            "rs/lib/src/lib.rs 6 why\nrs/lib/src/gone.rs 1 why": "rs/lib/src/gone.rs: 0 interval timers, 1 listed",
            "": "6 interval timers, 0 allowed",
        }.items():
            with self.subTest(listed):
                self.write("sh/rs/interval.allow", listed + "\n")
                result = self.run_script()
                self.assertEqual(result.returncode, 1 if error else 0, result.stderr)
                self.assertIn(error or "", result.stderr)

    def test_write_keeps_reasons(self):
        self.write("sh/rs/interval.allow", "rs/lib/src/lib.rs 1 why it stays\n")
        self.assertEqual(self.listed(), ["rs/lib/src/lib.rs 6 why it stays"])


if __name__ == "__main__":
    unittest.main()
