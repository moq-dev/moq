"""Verify which published surfaces sh/api-diff/scope.py selects for a diff."""

import importlib.util
import re
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("api_diff_scope", Path(__file__).with_name("scope.py"))
scope = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(scope)


def crate(name, directory, published=True, lib=True):
    return {"name": name, "dir": directory, "published": published, "lib": lib}


CRATES = [
    crate("net", "rs/net/"),
    crate("media", "rs/media/"),
    crate("relay", "rs/relay/"),
    crate("cli", "rs/cli/", lib=False),
    crate("qmux", "rs/qmux/"),
    crate("kio", "rs/kio/"),
    crate("kio-macros", "rs/kio/macros/", lib=False),
    crate("bench", "rs/bench/", published=False),
    crate("shim", "rs/shim/", published=False),
    crate("libmoq", "rs/libmoq/", lib=False),
    crate("moq-ffi", "rs/moq-ffi/", lib=False),
    crate("workspace-hack", "rs/workspace-hack/", published=False),
]
EDGES = [
    ("media", "net", "normal"),
    ("relay", "media", "normal"),
    ("relay", "shim", "build"),
    ("cli", "relay", "normal"),
    ("bench", "net", "normal"),
    # A dev-dependency reaches only the tests of the crate taking it.
    ("qmux", "net", "dev"),
    ("kio", "kio-macros", "normal"),
    ("libmoq", "net", "normal"),
    ("moq-ffi", "media", "normal"),
    *((name, "workspace-hack", "normal") for name in ("net", "media", "relay", "qmux", "kio")),
]
JS = {
    "net": {"@moq/net": True},
    "watch": {"@moq/watch": True},
    # Independently versioned, and still covered like the rest.
    "qmux": {"@moq/qmux": True},
    "common": {"@moq/common": False},
    # Deleted since the baseline, where it was published.
    "gone": {"@moq/gone": True},
    # Renamed in place from the published `@moq/old`; the new name isn't published yet.
    "renamed": {"@moq/new": False, "@moq/old": True},
}
RUST = {"net", "media", "relay", "qmux", "kio"}
EVERYTHING = {
    "rust": RUST,
    "js": {"@moq/net", "@moq/watch", "@moq/qmux", "@moq/gone", "@moq/old"},
    "ffi": True,
    "floors": True,
}
NOTHING = {"rust": set(), "js": set(), "ffi": False, "floors": False}


def unexpected():
    raise AssertionError("not consulted for this diff")


def pick(*paths, lock=unexpected, flake=unexpected):
    return scope.select(list(paths), CRATES, EDGES, JS, lock, flake)


class ScopeTest(unittest.TestCase):
    def test_docs_and_quests_select_nothing(self):
        self.assertEqual(pick("doc/setup/dev.md", "quest/0.22.0/x.md", "README.md", "js/watch/README.md"), NOTHING)

    def test_crate_selects_its_published_dependents(self):
        # cli has no library, bench is unpublished, and qmux takes net only for its tests.
        self.assertEqual(pick("rs/net/src/lib.rs")["rust"], {"net", "media", "relay"})
        self.assertEqual(pick("rs/media/Cargo.toml")["rust"], {"media", "relay"})

    def test_unpublished_build_dependency_reaches_its_dependents(self):
        self.assertEqual(pick("rs/shim/src/lib.rs"), {**NOTHING, "rust": {"relay"}})

    def test_targets_and_docs_are_no_api(self):
        self.assertEqual(
            pick("rs/net/tests/a.rs", "rs/net/benches/b.rs", "rs/net/examples/c.rs", "rs/net/CHANGELOG.md"), NOTHING
        )

    def test_nested_crate_owns_its_files(self):
        self.assertEqual(pick("rs/kio/macros/src/lib.rs")["rust"], {"kio"})

    def test_independently_versioned_packages_are_covered(self):
        self.assertEqual(pick("rs/qmux/src/lib.rs")["rust"], {"qmux"})
        self.assertEqual(pick("js/qmux/api/index.api.md")["js"], {"@moq/qmux"})

    def test_workspace_hack_selects_nothing(self):
        self.assertEqual(pick("rs/workspace-hack/Cargo.toml"), {**NOTHING, "floors": True})

    def test_js_selects_packages_whose_reports_or_manifest_moved(self):
        self.assertEqual(pick("js/net/src/connection.ts"), NOTHING)
        self.assertEqual(pick("js/net/api/index.api.md", "js/watch/package.json")["js"], {"@moq/net", "@moq/watch"})
        self.assertEqual(pick("js/common/package.json"), {**NOTHING, "floors": True})
        self.assertEqual(pick("js/gone/package.json")["js"], {"@moq/gone"})
        # The published name a rename drops, so its removal is diffed.
        self.assertEqual(pick("js/renamed/package.json")["js"], {"@moq/old"})

    def test_js_renderer_selects_every_package(self):
        self.assertEqual(pick("js/common/api.ts"), {**NOTHING, "js": EVERYTHING["js"]})

    def test_ffi_follows_its_generators_inputs(self):
        self.assertTrue(pick("rs/libmoq/src/lib.rs")["ffi"])
        self.assertTrue(pick("rs/libmoq/build.rs")["ffi"])
        self.assertTrue(pick("rs/libmoq/header.rs")["ffi"])
        self.assertTrue(pick("rs/moq-ffi/src/session.rs")["ffi"])
        self.assertTrue(pick("cpp/moq/uniffi.toml")["ffi"])
        self.assertEqual(pick("sh/build-ffi.sh"), {**NOTHING, "ffi": True})
        self.assertFalse(pick("rs/libmoq/c-tests/a.c")["ffi"])
        self.assertFalse(pick("rs/moq-ffi/examples/a.rs")["ffi"])
        # Only the crates themselves: a dependency's source cannot move either header.
        self.assertFalse(pick("rs/media/src/lib.rs")["ffi"])

    def test_lockfile_seeds_the_crates_it_reaches(self):
        self.assertEqual(pick("Cargo.lock", lock=lambda: ["media"]), {**NOTHING, "rust": {"media", "relay"}})
        self.assertEqual(pick("Cargo.lock", lock=lambda: ["moq-ffi"]), {**NOTHING, "ffi": True})
        self.assertEqual(pick("Cargo.toml", "Cargo.lock", lock=lambda: "ALL"), EVERYTHING)

    def test_floors_follow_every_manifest_that_declares_one(self):
        for path in (
            "pyproject.toml",
            "py/moq-rs/pyproject.toml",
            "Cargo.toml",
            "rs/net/Cargo.toml",
            "rs/kio/macros/Cargo.toml",
            "js/net/package.json",
        ):
            self.assertTrue(pick(path, lock=lambda: [])["floors"], path)
        for path in ("test/other/pyproject.toml", "package.json", "Cargo.lock", "rs/net/src/lib.rs"):
            self.assertFalse(pick(path, lock=lambda: [])["floors"], path)

    def test_flake_lock_selects_everything_unless_only_toolless_inputs_moved(self):
        self.assertEqual(pick("flake.lock", flake=lambda: {"quest"}), NOTHING)
        self.assertEqual(pick("flake.lock", flake=lambda: {"quest", "nixpkgs"}), EVERYTHING)
        self.assertEqual(pick("flake.lock", flake=lambda: {"full"}), EVERYTHING)

    def test_tooling_selects_everything(self):
        for path in (
            "sh/api-diff/run.sh",
            "sh/api-diff/breaks.awk",
            "sh/quest.sh",
            "sh/rs/lock-seeds.py",
            "sh/flake-inputs.py",
            "flake.nix",
            "rust-toolchain.toml",
            ".cargo/config.toml",
        ):
            self.assertEqual(pick(path), EVERYTHING, path)


class RepositoryTest(unittest.TestCase):
    """The facts about this repository the selector relies on."""

    @classmethod
    def setUpClass(cls):
        cls.crates, cls.edges = scope.workspace()

    def test_only_moq_ffi_exports_uniffi_items(self):
        # rs/uniffi-bindgen is the binding generator, run as a tool; it exports nothing.
        users = {crate for crate, dep, _ in self.edges if dep == "uniffi"}
        self.assertEqual(users - {"uniffi-bindgen"}, {"moq-ffi"})

    def test_libmoq_header_reads_only_its_own_source(self):
        build = (ROOT / "rs/libmoq/header.rs").read_text()
        self.assertIn(".with_src(", build)
        self.assertNotRegex(build, r"\.with_crate\(|\.with_parse_deps\(|parse_deps\s*:")

    def test_crate_directories_match_the_ffi_names(self):
        dirs = {c["name"]: c["dir"] for c in self.crates}
        self.assertEqual(
            {name: dirs[name] for name in scope.FFI_CRATES}, {"libmoq": "rs/libmoq/", "moq-ffi": "rs/moq-ffi/"}
        )
        for path in scope.FFI_CONFIG:
            self.assertTrue((ROOT / path).is_file(), path)

    def test_published_packages_include_independently_versioned_ones(self):
        packages = scope.js_workspace("HEAD")
        self.assertEqual(packages["qmux"], {"@moq/qmux": True})
        self.assertEqual(packages["common"], {"@moq/common": False})
        published = {c["name"] for c in self.crates if c["published"] and c["lib"]}
        self.assertTrue({"kuic", "kio", "qmux", "moq-net"} <= published)
        self.assertNotIn("moq-bench", published)

    def test_renderer_pattern_names_files_that_exist(self):
        for name in ("api", "bundled", "deps"):
            path = f"js/common/{name}.ts"
            self.assertTrue((ROOT / path).is_file(), path)
            self.assertRegex(path, scope.JS_RENDERER)
        imports = re.findall(r'from "\./([^"]+)"', (ROOT / "js/common/api.ts").read_text())
        imports += re.findall(r'from "\./([^"]+)"', (ROOT / "js/common/bundled.ts").read_text())
        for imported in imports:
            self.assertRegex(
                f"js/common/{imported}", scope.JS_RENDERER, "the renderer imports a file the pattern misses"
            )

    def test_real_selection(self):
        js = scope.js_workspace("HEAD")
        lock = flake = unexpected
        picked = scope.select(["rs/moq-net/src/lib.rs"], self.crates, self.edges, js, lock, flake)
        self.assertTrue({"moq-net", "hang", "moq-mux"} <= picked["rust"])
        self.assertFalse(picked["ffi"])
        self.assertEqual(scope.select(["doc/index.md"], self.crates, self.edges, js, lock, flake), NOTHING)


class CommandTest(unittest.TestCase):
    def test_prints_one_line_per_surface(self):
        # Against HEAD, only the working tree's changes count, so this may print nothing.
        printed = subprocess.run(
            ["python3", "sh/api-diff/scope.py", "HEAD"], cwd=ROOT, check=True, capture_output=True, text=True
        ).stdout
        for line in printed.splitlines():
            self.assertRegex(line, r"^(rust [a-z0-9-]+|js @moq/[a-z0-9-]+|ffi|floors)$")


if __name__ == "__main__":
    unittest.main()
