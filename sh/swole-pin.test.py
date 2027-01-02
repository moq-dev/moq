"""Verify swole-pin.py checks every Cargo.lock that pins swole against flake.lock."""

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("swole_pin", Path(__file__).with_name("swole-pin.py"))
swole_pin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(swole_pin)

REV_A = "a13da59cec92e62838ba4a423fc450dacda48017"
REV_B = "0cc50d407c662049f350a50a5abe9fd65b2dbdea"


def lock_text(rev: str | None) -> str:
    if rev is None:
        return '[[package]]\nname = "other"\nversion = "0.1.0"\n'
    return (
        "[[package]]\n"
        'name = "swole"\n'
        'version = "0.6.1"\n'
        f'source = "git+https://github.com/kixel-ai/swole?rev={rev}#{rev}"\n'
    )


class SwolePinTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "flake.lock").write_text(
            json.dumps(
                {
                    "nodes": {
                        "root": {"inputs": {"swole": "swole_2"}},
                        "swole_2": {"locked": {"rev": REV_A}},
                    }
                }
            )
        )

    def write(self, rel: str, text: str) -> Path:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return Path(rel)

    def test_matching_root_and_standalone_locks_pass(self):
        locks = [
            self.write("Cargo.lock", lock_text(REV_A)),
            self.write("rattle/live_cases/Cargo.lock", lock_text(REV_A)),
            self.write("rattle/other/Cargo.lock", lock_text(None)),
        ]
        swole_pin.check(self.root, locks)

    def test_drifted_standalone_lock_fails(self):
        locks = [
            self.write("Cargo.lock", lock_text(REV_A)),
            self.write("rattle/live_cases/Cargo.lock", lock_text(REV_B)),
        ]
        with self.assertRaises(SystemExit) as ctx:
            swole_pin.check(self.root, locks)
        self.assertIn("rattle/live_cases/Cargo.lock", str(ctx.exception))

    def test_drifted_root_or_registry_lock_fails(self):
        locks = [self.write("Cargo.lock", lock_text(REV_B))]
        with self.assertRaises(SystemExit) as ctx:
            swole_pin.check(self.root, locks)
        self.assertIn("Cargo.lock", str(ctx.exception))

        locks = [
            self.write("Cargo.lock", lock_text(REV_A)),
            self.write(
                "rattle/live_cases/Cargo.lock",
                '[[package]]\nname = "swole"\nversion = "0.6.1"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n',
            ),
        ]
        with self.assertRaises(SystemExit) as ctx:
            swole_pin.check(self.root, locks)
        self.assertIn("rattle/live_cases/Cargo.lock", str(ctx.exception))

    def test_matching_lock_with_a_second_swole_fails(self):
        for source in ('source = "registry+https://github.com/rust-lang/crates.io-index"\n', ""):
            extra = f'[[package]]\nname = "swole"\nversion = "0.2.0"\n{source}'
            with self.subTest(source=source):
                with self.assertRaises(SystemExit):
                    swole_pin.check(self.root, [self.write("Cargo.lock", lock_text(REV_A) + extra)])


if __name__ == "__main__":
    unittest.main()
