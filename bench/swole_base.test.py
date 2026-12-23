#!/usr/bin/env python3
"""Tests for the selection bench/swole_base.py checks; sh/gh/nightly.test.py pairs across a real bump."""

import unittest
from pathlib import Path

import swole_base

TOP, TREE = Path("/repo"), Path("/tree")


def package(name, benches, features=()):
    return {
        "name": name,
        "manifest_path": f"/tree/rs/{name}/Cargo.toml",
        "targets": [{"name": name, "kind": ["lib"]}, *({"name": bench, "kind": ["bench"]} for bench in benches)],
        "features": dict.fromkeys(features, []),
    }


PACKAGES = [package("kio", ["waiter"]), package("moq-net", ["session"], ["fuzz"]), package("moq-msf", [])]


class Selection(unittest.TestCase):
    def select(self, *args):
        return swole_base.selection(list(args), PACKAGES, TOP, TREE)

    def test_drops_only_what_the_base_lacks(self):
        self.assertEqual(
            self.select(
                *("--locked", "-p", "moq-net", "-p", "added", "--features", "moq-net/_fuzz,moq-net/fuzz"),
                *("--bench", "session", "--bench", "added"),
            ),
            ["--locked", "-p", "moq-net", "--features", "moq-net/fuzz", "--bench", "session"],
        )

    def test_a_manifest_moves_into_the_base(self):
        self.assertEqual(
            self.select("--locked", "--manifest-path", "/repo/rs/kio/Cargo.toml", "--bench", "waiter"),
            ["--locked", "--manifest-path", "/tree/rs/kio/Cargo.toml", "--bench", "waiter"],
        )

    def test_a_base_without_the_benches_selects_nothing(self):
        # Cargo would otherwise build the package's default targets instead.
        self.assertEqual(self.select("--locked", "-p", "moq-msf", "--bench", "catalog"), [])
        self.assertEqual(self.select("--locked", "-p", "kio", "--bench", "added"), [])


if __name__ == "__main__":
    unittest.main()
