"""Verify which narrow flake inputs a flake.lock change moves, on the real lockfile."""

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

LOCK = json.loads((ROOT / "flake.lock").read_text())


def moved(*inputs):
    """The real lockfile with each root input's own node given a new revision."""
    lock = copy.deepcopy(LOCK)
    for name in inputs:
        node = lock["nodes"][flake.resolve(lock, lock["nodes"][lock["root"]]["inputs"][name])]
        node["locked"]["rev"] = "0" * 40
    return lock


class FlakeInputsTest(unittest.TestCase):
    def test_an_unchanged_lock_narrows_to_nothing_and_keeps_everything(self):
        self.assertEqual(flake.classify(LOCK, copy.deepcopy(LOCK)), "full")

    def test_a_quest_bump_that_keeps_nixpkgs_moves_quest_alone(self):
        self.assertEqual(flake.classify(LOCK, moved("quest")), "quest")

    def test_a_swole_bump_moves_swole_alone(self):
        self.assertEqual(flake.classify(LOCK, moved("swole")), "swole")
        self.assertEqual(flake.classify(LOCK, moved("quest", "swole")), "quest swole")

    def test_moving_the_nixpkgs_moq_follows_from_quest_is_full(self):
        # moq's nixpkgs follows quest's, so this one node moves nixpkgs, quest, and rust-overlay.
        self.assertEqual(flake.classify(LOCK, moved("nixpkgs")), "full")
        self.assertEqual(flake.classify(LOCK, moved("quest", "nixpkgs")), "full")

    def test_any_other_input_is_full(self):
        for name in LOCK["nodes"][LOCK["root"]]["inputs"]:
            if name not in flake.NARROW:
                with self.subTest(input=name):
                    self.assertEqual(flake.classify(LOCK, moved(name)), "full")

    def test_a_follows_change_moves_the_input_it_repoints(self):
        lock = copy.deepcopy(LOCK)
        # swole's own rust-overlay pin differs from the one moq's root reads.
        lock["nodes"]["swole"]["inputs"]["rust-overlay"] = ["rust-overlay"]
        self.assertEqual(flake.classify(LOCK, lock), "swole")

    def test_a_lockfile_shape_change_is_full(self):
        added = copy.deepcopy(LOCK)
        added["nodes"][added["root"]]["inputs"]["extra"] = "systems"
        version = copy.deepcopy(LOCK)
        version["version"] += 1
        for lock in (added, version):
            self.assertEqual(flake.classify(LOCK, lock), "full")


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
