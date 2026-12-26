#!/usr/bin/env python3
"""Check which benchmarks sh/gh/benches.py finds, and how it groups them."""

import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("benches", Path(__file__).with_name("benches.py"))
benches = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benches)


class BenchesTest(unittest.TestCase):
    def rust(self, groups, counted=(), **packages):
        """The runs over packages given as {target: required features}."""
        metadata = {
            "packages": [
                {
                    "name": name,
                    "manifest_path": f"/repo/{name}/Cargo.toml",
                    "targets": [{"name": name, "kind": ["lib"]}]
                    + [{"name": t, "kind": ["bench"], "required-features": f} for t, f in targets.items()],
                }
                for name, targets in packages.items()
            ]
        }
        done = subprocess.CompletedProcess([], 0, stdout=json.dumps(metadata))
        with (
            patch.object(benches.subprocess, "run", return_value=done),
            patch.object(benches, "counted", return_value=set(counted)),
            patch.multiple(benches, RUST=groups, FEATURES={"net": ["base"]}, AMBIGUOUS={"auth"}, ALONE={"ring"}),
        ):
            return benches.rust()

    def test_a_new_target_joins_its_package_and_a_new_package_joins_extra(self):
        groups = {"one": {"net": ["net"], "track": ["net::track"]}, "two": {"extra": []}}
        self.assertEqual(
            self.rust(groups, net={"track": [], "added": ["codec"]}, fresh={"first": []}, unbenched={}),
            [
                ["one", "net", "-p", "net", "--features", "net/base,net/codec", "--bench", "added"],
                ["one", "track", "-p", "net", "--features", "net/base", "--bench", "track"],
                ["two", "extra", "-p", "fresh", "--bench", "first"],
            ],
        )

    def test_a_label_can_run_each_target_alone_or_by_manifest(self):
        self.assertEqual(
            self.rust({"one": {"ring": ["ring"], "auth": ["auth"]}}, ring={"a": [], "b": []}, auth={"jwt": []}),
            [
                ["one", "ring-a", "-p", "ring", "--bench", "a"],
                ["one", "ring-b", "-p", "ring", "--bench", "b"],
                ["one", "auth", "--manifest-path", "/repo/auth/Cargo.toml", "--bench", "jwt"],
            ],
        )

    def test_a_name_that_would_run_another_labels_target_fails(self):
        groups = {"one": {"a": ["net::codec", "json"], "b": ["net"]}}
        with self.assertRaisesRegex(SystemExit, "--bench table would also run net's"):
            self.rust(groups, net={"codec": [], "table": []}, json={"table": []})

    def test_a_claim_on_a_missing_target_fails(self):
        with self.assertRaisesRegex(SystemExit, "net::gone is not a timed bench target"):
            self.rust({"one": {"a": ["net::gone"]}}, net={"codec": []})

    def test_a_counted_target_is_left_out(self):
        groups = {"one": {"net": ["net"]}, "two": {"extra": []}}
        packages = {"net": {"codec": [], "session": []}, "json": {"table": []}}
        self.assertEqual(
            self.rust(groups, counted=[("net", "codec"), ("json", "table")], **packages),
            [["one", "net", "-p", "net", "--features", "net/base", "--bench", "session"]],
        )
        with self.assertRaisesRegex(SystemExit, "net::codec is not a timed bench target"):
            self.rust({"one": {"a": ["net::codec"]}}, counted=[("net", "codec")], **packages)

    def test_a_label_never_runs_a_counted_target_by_name(self):
        with self.assertRaisesRegex(SystemExit, "--bench table would also run json's"):
            self.rust(
                {"one": {"a": ["net", "json"]}},
                counted=[("json", "table")],
                net={"table": []},
                json={"table": [], "codec": []},
            )

    def test_the_counted_targets_are_read_from_the_instructions_script(self):
        self.assertIn(("moq-net", "codec"), benches.counted(benches.ROOT))

    def test_a_script_runs_unless_it_is_local_a_test_or_loaded(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name, text in {
                "js/net/bench/frames.ts": 'const column = "track";',
                "js/net/bench/track.ts": 'import type { Case } from "./track-page.ts";',
                "js/net/bench/track-page.ts": "",
                "js/net/bench/track.test.ts": 'import "./track.ts";',
                "js/net/bench/manual.ts": "",
                "js/hang/bench/jitter.ts": "",
                "js/json/bench/codec.ts": "",
            }.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(text)
            with patch.multiple(benches, ROOT=root, LOCAL={"js/net/bench/manual.ts"}, LABELS={"hang/jitter": "jitter"}):
                self.assertEqual(
                    benches.javascript(),
                    [
                        ["js", "jitter", "hang/jitter"],
                        ["js", "json-codec", "json/codec"],
                        ["js", "frames", "net/frames"],
                        ["js", "track", "net/track"],
                    ],
                )


if __name__ == "__main__":
    unittest.main()
