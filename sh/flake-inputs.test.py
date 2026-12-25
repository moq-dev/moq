"""Verify which root flake inputs a flake.lock change moves."""

import copy
import importlib.util
import json
import sys
import unittest
from pathlib import Path

import parallel_tests

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location("flake_inputs", Path(__file__).with_name("flake-inputs.py"))
flake = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(flake)


def node(rev, **inputs):
    return {"locked": {"rev": rev}, "original": {}, "inputs": inputs}


# moq's shape: nixpkgs and rust-overlay follow quest's, and quest's own tool follows
# quest back, as token-max does.
LOCK = {
    "version": 7,
    "root": "root",
    "nodes": {
        "root": {
            "inputs": {
                "nixpkgs": ["quest", "nixpkgs"],
                "quest": "quest",
                "rust-overlay": ["quest", "rust-overlay"],
                "swole": "swole",
            }
        },
        "quest": node("q1", nixpkgs="nixpkgs", tool="tool", **{"rust-overlay": "rust-overlay"}),
        "tool": node("t1", quest=["quest"], nixpkgs=["quest", "nixpkgs"]),
        "nixpkgs": node("n1"),
        "rust-overlay": node("r1", nixpkgs=["quest", "nixpkgs"]),
        "swole": node("s1", nixpkgs=["quest", "nixpkgs"], overlay="swole-overlay"),
        "swole-overlay": node("o1"),
    },
}


def bumped(*nodes):
    lock = copy.deepcopy(LOCK)
    for name in nodes:
        lock["nodes"][name]["locked"]["rev"] = "bumped"
    return lock


class FlakeInputsTest(unittest.TestCase):
    def test_an_unchanged_lock_moves_nothing(self):
        self.assertEqual(flake.moved(LOCK, copy.deepcopy(LOCK)), set())

    def test_a_bump_moves_its_input_alone(self):
        self.assertEqual(flake.moved(LOCK, bumped("quest")), {"quest"})
        self.assertEqual(flake.moved(LOCK, bumped("swole")), {"swole"})
        self.assertEqual(flake.moved(LOCK, bumped("swole-overlay")), {"swole"})
        # The tool follows quest back up, so it is compared by reference, not unrolled.
        self.assertEqual(flake.moved(LOCK, bumped("tool")), {"quest"})
        # The root overlay is quest's own, so its bump moves both.
        self.assertEqual(flake.moved(LOCK, bumped("rust-overlay")), {"quest", "rust-overlay"})

    def test_a_followed_node_moves_every_input_reading_it(self):
        self.assertEqual(flake.moved(LOCK, bumped("nixpkgs")), {"nixpkgs", "quest", "rust-overlay", "swole"})

    def test_a_follows_change_moves_the_input_it_repoints(self):
        lock = copy.deepcopy(LOCK)
        lock["nodes"]["swole"]["inputs"]["overlay"] = ["rust-overlay"]
        self.assertEqual(flake.moved(LOCK, lock), {"swole"})

    def test_a_lockfile_shape_change_moves_everything(self):
        added = copy.deepcopy(LOCK)
        added["nodes"]["root"]["inputs"]["extra"] = "nixpkgs"
        version = copy.deepcopy(LOCK)
        version["version"] += 1
        for lock in (added, version):
            self.assertIsNone(flake.moved(LOCK, lock))

    def test_the_real_lockfile_resolves(self):
        # Every follows path in the checked-in lock resolves, cycles included.
        real = json.loads((ROOT / "flake.lock").read_text())
        self.assertEqual(flake.moved(real, copy.deepcopy(real)), set())


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
