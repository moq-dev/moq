import importlib.util
import json
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("fanout", Path(__file__).with_name("fanout.py"))
fanout = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fanout)


class Fanout(unittest.TestCase):
    def test_hybrid_counts_sum_each_pmu_that_ran(self):
        stat = "\n".join(
            [
                "1200,,cpu_atom/instructions/u,100,100.00,,",
                "<not counted>,,cpu_core/instructions/u,0,0.00,,",
                "34,,cpu_atom/instructions/u,100,100.00,,",
            ]
        )
        self.assertEqual(fanout.parse_stat(stat), 1234)

    def test_multiplexed_or_absent_counts_are_refused(self):
        with self.assertRaisesRegex(ValueError, "multiplexed"):
            fanout.parse_stat("1200,,instructions/u,100,50.00,,")
        with self.assertRaisesRegex(ValueError, "no instructions"):
            fanout.parse_stat("<not counted>,,cpu_core/instructions/u,0,0.00,,")

    def test_each_count_divides_the_cycles_it_added_by_the_groups_delivered(self):
        counts = {0: 1_000, fanout.cycles("model", 4): 1_000 + 7 * fanout.cycles("model", 4) * 4}
        with patch.object(fanout, "count", side_effect=lambda _, args, __: counts[args[1]]) as counted:
            self.assertEqual(fanout.per_group("model", "bin", 4, "0"), 7)
        self.assertEqual(counted.call_count, 2 * fanout.REPEATS)
        self.assertEqual(fanout.cycles("session", 512), 196)
        self.assertEqual(fanout.cycles("model", 2_000_000), 1)

    def test_summary_names_unsupported_cells(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            rows = [
                dict(label="base", scenario="session", subscribers=8, per_group=None),
                dict(label="current", scenario="session", subscribers=8, per_group=12.5),
            ]
            (run / "fanout.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))
            with patch("builtins.print") as printed:
                fanout.summarize(run)
            table = "\n".join(str(call.args[0]) for call in printed.call_args_list)
            self.assertIn("unsupported", table)
            self.assertIn("12.5", table)
            self.assertEqual(json.loads((run / "fanout-summary.json").read_text()), rows)

    def test_rewrite_manifest_resolves_kio_from_each_checkout(self):
        harness = (
            "[package]\n"
            'name = "fanout-model"\n'
            "[dependencies]\n"
            'kio = { git = "https://github.com/kixel-ai/kio", rev = "oldrev" }\n'
            'moq-net = { path = "../../../rs/moq-net" }\n'
        )
        cases = [
            (
                '[workspace.dependencies]\nkio = { path = "rs/kio", version = "0.6.2" }\n',
                lambda checkout: {"path": str((checkout / "rs/kio").resolve())},
            ),
            (
                '[workspace.dependencies]\nkio = { git = "https://github.com/kixel-ai/kio", rev = "newrev" }\n',
                lambda _: {"git": "https://github.com/kixel-ai/kio", "rev": "newrev"},
            ),
            (
                '[workspace.dependencies]\nkio = "0.7.0"\n',
                lambda _: "0.7.0",
            ),
        ]
        for workspace_toml, expected in cases:
            with self.subTest(workspace_toml=workspace_toml), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                checkout = root / "checkout"
                checkout.mkdir()
                (checkout / "Cargo.toml").write_text(workspace_toml)
                manifest = root / "Cargo.toml"
                manifest.write_text(harness)
                fanout.rewrite_manifest(manifest, checkout)
                parsed = tomllib.loads(manifest.read_text())
                self.assertEqual(parsed["dependencies"]["kio"], expected(checkout))
                self.assertEqual(
                    parsed["dependencies"]["moq-net"],
                    {"path": str((checkout / "rs/moq-net").resolve())},
                )

    def test_rewrite_manifest_enables_async_where_a_checkout_makes_it_opt_in(self):
        root = Path(__file__).resolve().parents[1]
        cases = [("[features]\nasync = []\n", ["async"]), ("[features]\n_fuzz = []\n", None), ("", None)]
        for name in ("model", "session"):
            harness = (root / f"bench/fanout/{name}/Cargo.toml").read_text()
            for features, expected in cases:
                with (
                    self.subTest(name=name, features=features),
                    tempfile.TemporaryDirectory() as directory,
                ):
                    checkout = Path(directory) / "checkout"
                    (checkout / "rs/moq-net").mkdir(parents=True)
                    (checkout / "rs/moq-net/Cargo.toml").write_text(features)
                    (checkout / "Cargo.toml").write_text('[workspace.dependencies]\nkio = "0.7.0"\n')
                    manifest = Path(directory) / "Cargo.toml"
                    manifest.write_text(harness)
                    fanout.rewrite_manifest(manifest, checkout)
                    moq_net = tomllib.loads(manifest.read_text())["dependencies"]["moq-net"]
                    self.assertEqual(moq_net.get("features"), expected)

    def test_rewrite_manifest_selects_each_checkouts_write_api(self):
        cases = [
            ("pub fn append_group(&self, start: Timestamp) -> Result<group::Producer> {", ["write-split"]),
            ("pub fn append_group<B: IntoBytes>(&self, timestamp: Timestamp, data: B) -> Result<P> {", ["write-pair"]),
            ("pub fn append_group(&self, mut frame: frame::Frame) -> Result<group::Producer> {", None),
        ]
        root = Path(__file__).resolve().parents[1]
        harness = (root / "bench/fanout/model/Cargo.toml").read_text()
        for signature, default in cases:
            with self.subTest(signature=signature), tempfile.TemporaryDirectory() as directory:
                checkout = Path(directory) / "checkout"
                (checkout / "rs/moq-net/src/model").mkdir(parents=True)
                (checkout / "rs/moq-net/src/model/track.rs").write_text(f"impl Producer {{\n\t{signature}\n}}\n")
                (checkout / "Cargo.toml").write_text('[workspace.dependencies]\nkio = "0.7.0"\n')
                manifest = Path(directory) / "Cargo.toml"
                manifest.write_text(harness)
                fanout.rewrite_manifest(manifest, checkout)
                self.assertEqual(tomllib.loads(manifest.read_text())["features"].get("default"), default)

    def test_fanout_manifests_match_workspace_kio_source(self):
        root = Path(__file__).resolve().parents[1]
        expected = tomllib.loads(f"[dependencies]\n{fanout.kio_dependency_line(root)}\n")["dependencies"]["kio"]
        for manifest in sorted((root / "bench/fanout").glob("*/Cargo.toml")):
            with self.subTest(manifest=manifest.relative_to(root)):
                kio = tomllib.loads(manifest.read_text())["dependencies"]["kio"]
                # A path counts from the manifest's own directory.
                if "path" in kio:
                    kio = {**kio, "path": str((manifest.parent / kio["path"]).resolve())}
                self.assertEqual(kio, expected)


if __name__ == "__main__":
    unittest.main()
