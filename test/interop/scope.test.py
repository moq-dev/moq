#!/usr/bin/env python3
"""The clients `just test interop --changed` picks for a diff, through run.sh --print-scope."""

import os
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import scope

ROOT = Path(__file__).resolve().parents[2]
ACTIVE = {
    "publishers": {"rust", "python", "cpp", "js"},
    "subscribers": {"rust", "python", "cpp", "js", "js-native-node", "js-native-bun", "c"},
}
FROZEN = {"go", "kt", "swift"}


def closure(*roots):
    """The crates `roots` build on, read from the manifests themselves rather than scope.py's walk."""
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["dependencies"]
    found, pending = set(), [ROOT / "rs" / root for root in roots]
    while pending:
        crate = pending.pop().resolve()
        if crate in found:
            continue
        found.add(crate)
        manifest = tomllib.loads((crate / "Cargo.toml").read_text())
        for table in (manifest, *manifest.get("target", {}).values()):
            for name, spec in {**table.get("dependencies", {}), **table.get("build-dependencies", {})}.items():
                base = crate
                if isinstance(spec, dict) and spec.get("workspace"):
                    base, spec = ROOT, workspace[name]
                if isinstance(spec, dict) and "path" in spec:
                    pending.append(base / spec["path"])
    return {crate.relative_to(ROOT).as_posix() for crate in found}


class Select(unittest.TestCase):
    """The selection alone, over the real workspace."""

    @classmethod
    def setUpClass(cls):
        cls.workspace = scope.cargo_workspace()
        cls.crates = cls.workspace[0]

    def select(self, *paths):
        return scope.select(paths, lambda: self.workspace)[:2]

    def test_binding_closure_is_active(self):
        found = closure("moq-ffi", "libmoq")
        self.assertLessEqual({"rs/moq-audio", "rs/moq-video", "rs/moq-mux", "rs/moq-net", "rs/kio/macros"}, found)
        for crate in found:
            with self.subTest(crate=crate):
                # Only the C client links libmoq.
                want = ("rust", ["c"]) if crate == "rs/libmoq" else ("active", [])
                self.assertEqual(self.select(f"{crate}/src/lib.rs"), want)

    def test_relay_and_clients_are_active(self):
        for crate in closure("moq-relay") | {"rs/moq-cli", "rs/moq-interop", "rs/uniffi-bindgen"}:
            with self.subTest(crate=crate):
                self.assertEqual(self.select(f"{crate}/src/lib.rs"), ("active", []))

    def test_other_crates_are_rust_only(self):
        for name in ("moq-hls", "moq-rtmp", "moq-rtsp", "moq-srt", "moq-webrtc", "moq-archive", "moq-transcode"):
            with self.subTest(crate=name):
                self.assertEqual(self.select(f"{self.crates[name]}src/lib.rs"), ("rust", []))

    def test_dev_dependencies_do_not_reach(self):
        crates = {name: f"rs/{name}/" for name in (*scope.ROOTS, *scope.ALONE, "built", "nested", "tested")}
        edges = [("moq-ffi", "built", "build"), ("built", "nested", "normal"), ("moq-ffi", "tested", "dev")]
        active = scope.active_crates(crates, edges)
        self.assertLessEqual({"built", "nested"}, active)
        self.assertNotIn("tested", active)

    def test_renamed_root_fails(self):
        with self.assertRaises(SystemExit):
            scope.active_crates({"moq-net": "rs/moq-net/"}, [])

    def test_shared_paths_are_active(self):
        for path in (
            "js/net/src/index.ts",
            "js/hang/src/index.ts",
            "vectors/protocol/x.json",
            "cpp/moq/FFI_VERSION",
            "cpp/moq/cmake/moq-ffi.cmake",
            "rs/libmoq/native-libs/apple.txt",
            "Cargo.lock",
            "test/interop/interop.sh",
            "rs/removed-crate/src/lib.rs",
            "unheard/of",
        ):
            with self.subTest(path=path):
                self.assertEqual(self.select(path), ("active", []))

    def test_clients(self):
        for path, client in {
            "py/moq-rs/moq/__init__.py": "python",
            "go/wrapper/moq.go": "go",
            "sh/go/stage.sh": "go",
            "kt/moq/build.gradle.kts": "kt",
            "sh/kt/generate.sh": "kt",
            "swift/Sources/Moq/Moq.swift": "swift",
            "cpp/moq/include/moq.hpp": "cpp",
            "js/watch/src/index.ts": "js",
            "rs/libmoq/src/lib.rs": "c",
            "rs/moq-gst/src/lib.rs": "gst",
        }.items():
            with self.subTest(path=path):
                self.assertEqual(self.select(path), ("rust", [client]))
                # Whatever --active leaves out survives a shared change beside it.
                extra = [client] if client in FROZEN | {"gst"} else []
                self.assertEqual(self.select("rs/moq-ffi/src/lib.rs", path), ("active", extra))
                self.assertEqual(self.select(path, "rs/moq-hls/src/lib.rs"), ("rust", [client]))


class Run(unittest.TestCase):
    """run.sh end to end, with the changed paths stubbed."""

    def run_scope(self, *args, changed=()):
        with tempfile.TemporaryDirectory() as temp:
            stub = Path(temp) / "quest"
            stub.write_text('#!/usr/bin/env bash\nprintf "%s" "$CHANGED"\n')
            stub.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if not k.startswith(("INTEROP_", "HARNESS_"))}
            env.update(PATH=f"{temp}:{env['PATH']}", CHANGED="\n".join(changed))
            result = subprocess.run(
                ["bash", "test/interop/run.sh", *args, "--print-scope"],
                cwd=ROOT,
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
        fields = dict(line.split("=", 1) for line in result.stdout.splitlines())
        if not fields:
            return None
        axes = {axis: fields[axis].split(",") for axis in ("publishers", "subscribers")}
        for clients in axes.values():
            self.assertEqual(len(clients), len(set(clients)))
        return {axis: set(clients) for axis, clients in axes.items()}, fields["wire preflight"] == "1"

    def changed(self, *paths):
        return self.run_scope("--changed", "BASE", changed=paths)

    def test_all_selects_every_client(self):
        axes, wire = self.run_scope("--all")
        self.assertTrue(wire)
        self.assertEqual(axes["publishers"], ACTIVE["publishers"] | FROZEN)
        self.assertEqual(axes["subscribers"], ACTIVE["subscribers"] | FROZEN | {"gst"})

    def test_active(self):
        self.assertEqual(self.run_scope("--active"), (ACTIVE, True))

    def test_ffi_diff(self):
        self.assertEqual(self.changed("rs/moq-ffi/src/lib.rs"), (ACTIVE, True))

    def test_go_diff(self):
        self.assertEqual(
            self.changed("go/wrapper/moq.go"), ({"publishers": {"rust", "go"}, "subscribers": {"rust", "go"}}, False)
        )

    def test_ffi_and_frozen_diff(self):
        axes, wire = self.changed("rs/moq-ffi/src/lib.rs", "go/wrapper/moq.go", "rs/moq-gst/src/lib.rs")
        self.assertTrue(wire)
        self.assertEqual(axes["publishers"], ACTIVE["publishers"] | {"go"})
        self.assertEqual(axes["subscribers"], ACTIVE["subscribers"] | {"go", "gst"})

    def test_gateway_diff(self):
        self.assertEqual(
            self.changed("rs/moq-hls/src/lib.rs"), ({"publishers": {"rust"}, "subscribers": {"rust"}}, False)
        )

    def test_documentation_diff_runs_nothing(self):
        self.assertIsNone(self.changed("README.md", "doc/setup/dev.md", "quest/0.22.0/x.md"))
        self.assertIsNone(self.changed())

    def test_bad_arguments_fail(self):
        for args in (["--changed"], ["--changed", "--parallel"], ["--changed", "BASE", "--all"], ["--with", "nope"]):
            with self.subTest(args=args), self.assertRaises(subprocess.CalledProcessError):
                self.run_scope(*args)


if __name__ == "__main__":
    unittest.main()
