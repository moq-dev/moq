"""Verify which workspace crates a root Cargo.toml or Cargo.lock change seeds."""

import copy
import importlib.util
import sys
import unittest
from pathlib import Path

import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import parallel_tests

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("lock_seeds", Path(__file__).with_name("lock-seeds.py"))
seeds = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(seeds)

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def package(name, *dependencies, source=REGISTRY, checksum="0"):
    entry = {"name": name, "version": "1.0.0", "dependencies": list(dependencies)}
    if source:
        entry |= {"source": source, "checksum": checksum}
    return entry


def lock(*packages):
    return {"version": 4, "package": list(packages)}


def bumped(parsed, name):
    """`parsed` with `name`'s registry package given a new checksum, as a version bump would."""
    moved = copy.deepcopy(parsed)
    for entry in moved["package"]:
        if entry["name"] == name and "source" in entry:
            entry["checksum"] = "bumped"
    return moved


# `app` uses `leaf` through `mid`, `other` uses `solo`, and workspace-hack, which
# every crate depends on, unifies both.
GRAPH = lock(
    package("app", "mid", "workspace-hack", source=None),
    package("other", "solo", "workspace-hack", source=None),
    package("workspace-hack", "leaf", "solo", source=None),
    package("mid", "leaf"),
    package("leaf"),
    package("solo"),
)


class LockSeedsTest(unittest.TestCase):
    def test_a_bump_seeds_the_crates_that_reach_it_but_not_through_workspace_hack(self):
        self.assertEqual(seeds.lock_seeds(GRAPH, bumped(GRAPH, "leaf")), {"app"})
        self.assertEqual(seeds.lock_seeds(GRAPH, bumped(GRAPH, "solo")), {"other"})

    def test_an_unchanged_lock_seeds_nothing(self):
        self.assertEqual(seeds.lock_seeds(GRAPH, copy.deepcopy(GRAPH)), set())

    def test_a_removed_package_is_walked_in_the_base_graph(self):
        new = lock(
            package("app", "mid", "workspace-hack", source=None),
            package("other", "workspace-hack", source=None),
            package("workspace-hack", "leaf", source=None),
            package("mid", "leaf"),
            package("leaf"),
        )
        self.assertEqual(seeds.lock_seeds(GRAPH, new), {"other"})

    def test_a_member_entry_change_seeds_that_member(self):
        new = copy.deepcopy(GRAPH)
        new["package"][1]["dependencies"].remove("solo")
        # `solo` is still in the lock (workspace-hack keeps it), so only `other` moved.
        self.assertEqual(seeds.lock_seeds(GRAPH, new), {"other"})

    def test_a_package_only_workspace_hack_reaches_selects_everything(self):
        old = lock(*copy.deepcopy(GRAPH["package"]), package("hacked"))
        old["package"][2]["dependencies"].append("hacked")
        self.assertIsNone(seeds.lock_seeds(old, bumped(old, "hacked")))

    def test_a_lockfile_format_change_selects_everything(self):
        new = copy.deepcopy(GRAPH)
        new["version"] = 5
        self.assertIsNone(seeds.lock_seeds(GRAPH, new))

    def test_a_git_dependency_entry_resolves_without_its_commit(self):
        git = "git+https://github.com/example/dep?branch=main"
        old = lock(
            package("app", f"dep 1.0.0 ({git})", source=None),
            package("dep", source=f"{git}#aaaa"),
        )
        new = lock(
            package("app", f"dep 1.0.0 ({git})", source=None),
            package("dep", source=f"{git}#bbbb"),
        )
        self.assertEqual(seeds.lock_seeds(old, new), {"app"})

    def test_a_bare_entry_names_the_path_crate_beside_a_registry_one(self):
        # A workspace crate also pulled from crates.io at the same version, as kio has been.
        old = lock(
            package("app", "kio 1.0.0", f"kio 1.0.0 ({REGISTRY})", source=None),
            package("kio", "leaf", source=None),
            package("kio"),
            package("leaf"),
        )
        self.assertEqual(seeds.lock_seeds(old, bumped(old, "leaf")), {"kio"})

    def test_the_real_lockfile_follows_optional_features(self):
        # winit reaches moq-cli only through its optional `play` feature.
        real = tomllib.loads((ROOT / "Cargo.lock").read_text())
        found = seeds.lock_seeds(real, bumped(real, "winit"))
        self.assertIn("moq-cli", found)
        self.assertNotIn("moq-net", found)
        self.assertNotIn("workspace-hack", found)


class ManifestSeedsTest(unittest.TestCase):
    MEMBERS = {
        "uses": {"dependencies": {"dep": {"workspace": True}}},
        "dev": {"dev-dependencies": {"dep": {"workspace": True, "features": ["x"]}}},
        "target": {"target": {"cfg(unix)": {"dependencies": {"dep": {"workspace": True}}}}},
        "pinned": {"dependencies": {"dep": "1"}},
        "unrelated": {"dependencies": {"other": {"workspace": True}}},
    }
    BASE = {
        "workspace": {"members": ["rs/*"], "dependencies": {"dep": "1", "other": "1"}},
        "profile": {"dev": {"opt-level": 0}},
    }

    def test_a_workspace_dependency_change_seeds_the_crates_that_inherit_it(self):
        new = copy.deepcopy(self.BASE)
        new["workspace"]["dependencies"]["dep"] = "2"
        self.assertEqual(seeds.manifest_seeds(self.BASE, new, self.MEMBERS), {"uses", "dev", "target"})

    def test_a_shared_setting_change_selects_everything(self):
        for section in ("profile", "workspace"):
            with self.subTest(section=section):
                new = copy.deepcopy(self.BASE)
                if section == "profile":
                    new["profile"]["dev"]["opt-level"] = 1
                else:
                    new["workspace"]["lints"] = {"rust": {"unsafe_code": "deny"}}
                self.assertIsNone(seeds.manifest_seeds(self.BASE, new, self.MEMBERS))


if __name__ == "__main__":
    parallel_tests.main(sys.modules[__name__])
