"""Nightly reports accept measurements, refuse malformed data, flag regressions, and share one Pages bucket."""

import importlib.util
import json
import os
import re
import subprocess
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DAY = 86400
START = datetime(2026, 10, 1, tzinfo=timezone.utc).timestamp()
spec = importlib.util.spec_from_file_location("report", Path(__file__).with_name("bench-report.py"))
report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)


class ReportTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_values_refuse_smoke_and_malformed_reports(self):
        for entries in ([], {}, [None], [{"name": "", "unit": "ns", "value": 1}]):
            with self.assertRaises(ValueError):
                report.checked(entries)
        for number in (float("nan"), float("inf"), -1, None, True, "2"):
            with self.assertRaises(ValueError):
                report.value(number)
        for entries in ([{"name": "x", "unit": "unknown", "value": 1}], [{"name": "x", "unit": "ns", "value": 1}] * 2):
            with self.assertRaises(ValueError):
                report.checked(entries)

    def javascript(self, name, text):
        source = self.root / "raw" / f"{name}.csv"
        source.parent.mkdir(exist_ok=True)
        source.write_text(text)
        return report.javascript(self.root)

    def test_js_multiple_schemas(self):
        entries = self.javascript(
            "requests", "bun install v1.3\npaths,active_us,settled_us\n4,1.25,2.5\noperation,ns_per_op\nclose,0\n"
        )
        self.assertEqual([entry["value"] for entry in entries], [1.25, 2.5, 0])
        self.assertEqual(entries[0]["name"], "js/requests/paths=4/active_us")
        for text in ("Testing case\nSuccess\n", "paths,time_us\n4\n", "paths,time_us\n4,nan\n"):
            with self.assertRaises(ValueError):
                self.javascript("requests", text)

    def test_measured_columns(self):
        units = {
            column: report.measurement_unit(column)
            for column in (
                "us",
                "elapsed_ms",
                "ns_per_frame",
                "plain_ns_per_read",
                "size_bytes",
                "peak_bytes",
                "wire_bytes",
                "retained_bytes",
                "announce_streams",
                "spacing_millis",
                "mib_per_s",
                "overflowed_packets",
                "max_messages",
                "claim_items",
                "payload_bytes",
                "bytes",
                "frames_per_chunk",
                "nsamples",
                "runs",
            )
        }
        self.assertEqual(
            units,
            {
                "us": "us",
                "elapsed_ms": "ms",
                "ns_per_frame": "ns",
                "plain_ns_per_read": "ns",
                "size_bytes": "bytes",
                "peak_bytes": "bytes",
                "wire_bytes": "bytes",
                "retained_bytes": "bytes",
                "announce_streams": "streams",
                "spacing_millis": None,
                "mib_per_s": "MiB/s",
                "overflowed_packets": "packets",
                "max_messages": "messages",
                "claim_items": "items",
                # Workload dimensions, as the JS benchmarks name them.
                "payload_bytes": None,
                "bytes": None,
                "frames_per_chunk": None,
                "nsamples": None,
                "runs": None,
            },
        )

    def test_js_byte_measurements_do_not_become_dimensions(self):
        entries = self.javascript("compression", "bytes,us,size_bytes\n4,1.5,64\nmeasurement,size_bytes\nbundle,512\n")
        self.assertEqual(
            [(entry["name"], entry["unit"], entry["value"]) for entry in entries],
            [
                ("js/compression/bytes=4/us", "us", 1.5),
                ("js/compression/bytes=4/size_bytes", "bytes", 64),
                ("js/compression/measurement=bundle/size_bytes", "bytes", 512),
            ],
        )
        later = self.javascript("compression", "bytes,us,size_bytes\n4,2.5,128\nmeasurement,size_bytes\nbundle,1024\n")
        self.assertEqual([entry["name"] for entry in later], [entry["name"] for entry in entries])

    def junit(self, name, cases):
        """Write a nextest JUnit report of (binary, test, stdout) cases."""
        raw = self.root / "raw"
        raw.mkdir(exist_ok=True)
        body = "".join(
            f'<testcase name="{test}" classname="{binary}"><system-out>{stdout}</system-out>'
            "<system-err></system-err></testcase>"
            for binary, test, stdout in cases
        )
        (raw / name).write_text(f'<?xml version="1.0"?><testsuites><testsuite>{body}</testsuite></testsuites>')

    def test_rust_tests_record_each_benchmark_by_package_and_test(self):
        with self.assertRaises(ValueError):
            report.rust_tests(self.root)
        self.junit(
            "nextest-1.xml",
            [
                (
                    "kongest",
                    "bbr3::bench::benchmark_per_packet",
                    "\nrunning 1 test\nstate,size_bytes\npacket,40\n"
                    "steady,flight,cpu_ns,peak_bytes\nfalse,16,3170,1336\n"
                    "test bbr3::bench::benchmark_per_packet ... ok\n\n"
                    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 97 filtered out; finished in 0.05s\n",
                ),
                # Another controller's benchmark, named alike in the same package.
                (
                    "kongest",
                    "gcc::bench::benchmark_per_packet",
                    "steady,flight,cpu_ns\nfalse,16,2210\n",
                ),
            ],
        )
        self.junit(
            "nextest-2.xml",
            [
                (
                    "moq-tokio::integration",
                    "receive_credit::benchmark_receive_windows",
                    "path,mib_per_s,delivered_frames,evicted_streams,overflowed_packets\nloopback,812,1021,3,0\n"
                    "test receive_credit::benchmark_receive_windows has been running for over 60 seconds\n",
                ),
                (
                    "moq-bench::bin/moq-bench",
                    "stats::tests::benchmark_observation_contention",
                    "writers,snapshots,ns_per_sample\n1,0,57.39\n",
                ),
            ],
        )
        entries = report.rust_tests(self.root)
        self.assertEqual(
            [(entry["name"], entry["unit"], entry["value"]) for entry in entries],
            [
                ("rust-test/kongest/bbr3/bench/benchmark_per_packet/state=packet/size_bytes", "bytes", 40),
                ("rust-test/kongest/bbr3/bench/benchmark_per_packet/steady=false/flight=16/cpu_ns", "ns", 3170),
                (
                    "rust-test/kongest/bbr3/bench/benchmark_per_packet/steady=false/flight=16/peak_bytes",
                    "bytes",
                    1336,
                ),
                ("rust-test/kongest/gcc/bench/benchmark_per_packet/steady=false/flight=16/cpu_ns", "ns", 2210),
                (
                    "rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/mib_per_s",
                    "MiB/s",
                    812,
                ),
                (
                    "rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/delivered_frames",
                    "frames",
                    1021,
                ),
                (
                    "rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/evicted_streams",
                    "streams",
                    3,
                ),
                (
                    "rust-test/moq-tokio/receive_credit/benchmark_receive_windows/path=loopback/overflowed_packets",
                    "packets",
                    0,
                ),
                (
                    "rust-test/moq-bench/stats/tests/benchmark_observation_contention/writers=1/snapshots=0/ns_per_sample",
                    "ns",
                    57.39,
                ),
            ],
        )
        # A benchmark that prints no table, or a line its table cannot read, is refused.
        for stdout in ("\nrunning 1 test\nwriters=1 elapsed_ns=5\n", "writers,ns_per_sample\n1,2\nwarming up\n"):
            self.junit("nextest-2.xml", [("moq-bench", "benchmark_observation_contention", stdout)])
            with self.assertRaises(ValueError):
                report.rust_tests(self.root)

    def test_rust_capability_skip_keeps_the_other_measurements(self):
        measured = (
            "moq-uring::integration",
            "socket_queues::benchmark_socket_queues::default",
            "path,p99_ms\ntokio,2\n",
        )
        self.junit(
            "nextest.xml",
            [
                measured,
                (
                    "moq-uring::integration",
                    "socket_queues::benchmark_socket_queues::pool",
                    "\nrunning 1 test\n# benchmark skipped: io_uring is unavailable; Tokio has no receive pool\n"
                    "test socket_queues::benchmark_socket_queues::pool ... ok\n",
                ),
            ],
        )
        self.assertEqual(
            report.rust_tests(self.root),
            [
                {
                    "name": "rust-test/moq-uring/socket_queues/benchmark_socket_queues/default/path=tokio/p99_ms",
                    "unit": "ms",
                    "value": 2,
                }
            ],
        )
        for stdout in (
            "",
            "path,p99_ms\n",
            "# benchmark skipped: \n",
            "# benchmark skipped: unavailable\npath,p99_ms\n",
        ):
            self.junit(
                "nextest.xml",
                [measured, ("moq-uring::integration", "socket_queues::benchmark_socket_queues::pool", stdout)],
            )
            with self.assertRaises(ValueError):
                report.rust_tests(self.root)

    def test_sizes_record_shipping_bytes(self):
        (self.root / "sizes.json").write_text(
            json.dumps(
                {
                    "version": 1,
                    "bytes": {"release/moq-relay/moq-relay.tar.gz": 900, "js/net/gzip": 120},
                    "seconds": {"release-moq-relay": 300},
                }
            )
        )
        self.assertEqual(
            report.sizes(self.root),
            [
                {"name": "size/js/net/gzip", "unit": "bytes", "value": 120},
                {"name": "size/release/moq-relay/moq-relay.tar.gz", "unit": "bytes", "value": 900},
            ],
        )

    def test_video_quality_records_each_rows_grade(self):
        (self.root / "rows.json").write_text(
            json.dumps(
                {
                    "rows": {
                        "encode/openh264/zoom": {"vmaf_mean": 76.05, "vmaf_min": 68.64, "pop_ratio": 12.6},
                        "transcode/openh264/zoom/240p": {"vmaf_mean": 39.7, "vmaf_min": 34.2, "pop_ratio": 1.28},
                    }
                }
            )
        )
        entries = report.video_quality(self.root)
        self.assertEqual(
            entries[:3],
            [
                {"name": "video-quality/encode/openh264/zoom/pop_ratio", "unit": "x", "value": 12.6},
                {"name": "video-quality/encode/openh264/zoom/vmaf_mean", "unit": "vmaf", "value": 76.05},
                {"name": "video-quality/encode/openh264/zoom/vmaf_min", "unit": "vmaf", "value": 68.64},
            ],
        )
        # A row's three columns are one Kixel Quest benchmark, VMAF bigger and pops smaller is better.
        metrics = json.loads(report.kixel(entries, {}))
        self.assertEqual(
            metrics["samples"][0]["metrics"]["video-quality/encode/openh264/zoom"],
            {"pop_ratio": {"value": 12.6}, "vmaf_mean": {"value": 76.05}, "vmaf_min": {"value": 68.64}},
        )
        self.assertIn("vmaf", report.BIGGER)
        self.assertIn("x", report.SMALLER)

    def swole(self, label, benchmarks, base=None, schema_version=3):
        """Write a label's swole `--report` with {name: (base_ns, head_ns, (value, lower, upper))}."""
        report = {
            "schema_version": schema_version,
            "mode": "bench",
            "fingerprint": "x86_64-1a2b3c4d5e6f",
            "host": [],
        }
        if base is not None:
            report["base"] = base
        report["benchmarks"] = {}
        for name, (base_ns, head_ns, change) in benchmarks.items():
            entry = {"threaded": False}
            for side, time in (("base", base_ns), ("head", head_ns)):
                if time is not None:
                    entry[side] = {"time": {"value": time, "unit": "ns"}, "user time": {"value": time, "unit": "ns"}}
            if change is not None:
                entry["change"] = dict(zip(("value", "lower", "upper"), change), unit="head/base")
            report["benchmarks"][name] = entry
        path = self.root / "swole" / f"{label}.json"
        path.parent.mkdir(exist_ok=True)
        path.write_text(json.dumps(report))

    def test_rust_records_each_head_time_by_label(self):
        with self.assertRaises(ValueError):
            report.rust(self.root)
        self.swole(
            "kio",
            {
                "rs/kio/benches/lock.rs::lock[4]": (None, 20, None),
                "rs/kio/benches/lock.rs::gone": (5, None, None),
            },
        )
        self.assertEqual(
            report.rust(self.root),
            [
                {
                    "name": "rust/kio/rs/kio/benches/lock.rs::lock[4]",
                    "unit": "ns",
                    "value": 20,
                    "extra": "Median nanoseconds per call; x86_64-1a2b3c4d5e6f",
                }
            ],
        )
        self.assertIsNone(report.paired(self.root, "c2"))
        # Schema 2 reports remain accepted alongside schema 3.
        self.swole("kio", {"rs/kio/benches/lock.rs::lock[4]": (None, 20, None)}, schema_version=2)
        self.assertEqual(len(report.rust(self.root)), 1)
        # A label whose every benchmark is missing at this commit fails, as do other reports.
        self.swole("uring-udp_uring", {"rs/moq-uring/benches/udp_uring.rs::send": (5, None, None)})
        with self.assertRaises(ValueError):
            report.rust(self.root)
        for data in (
            {"schema_version": 1, "mode": "bench"},
            {"schema_version": 5, "mode": "bench"},
            {"schema_version": 2, "mode": "sim"},
            {"schema_version": 3, "mode": "sim"},
        ):
            (self.root / "swole" / "uring-udp_uring.json").write_text(json.dumps(data))
            with self.assertRaises(ValueError):
                report.rust(self.root)

    def paired_reports(self):
        self.swole(
            "kio",
            {
                "lock[4]": (100, 150, (1.5, 1.4, 1.6)),
                # Slower beyond the threshold, but its interval reaches back under it.
                "lock[1]": (100, 112, (1.12, 1.05, 1.19)),
                "added": (None, 7, None),
            },
            base="c1",
        )
        self.swole("gst", {"catalog": (100, 80, (0.8, 0.75, 0.85)), "removed": (9, None, None)}, base="c1")

    def test_paired_reports_classify_by_interval_and_gate_regressions(self):
        self.paired_reports()
        combined = report.paired(self.root, "c2")
        self.assertEqual((combined["commit"], combined["base"], combined["threshold_pct"]), ("c2", "c1", 10))
        self.assertEqual(
            {case["name"]: case["verdict"] for case in combined["cases"]},
            {
                "rust/gst/catalog": "faster",
                "rust/gst/removed": "removed",
                "rust/kio/lock[4]": "regression",
                "rust/kio/lock[1]": "unchanged",
                "rust/kio/added": "new",
            },
        )
        self.assertEqual(
            combined["cases"][2],
            {
                "name": "rust/kio/lock[4]",
                "base_ns": 100,
                "current_ns": 150,
                "change": {"value": 1.5, "lower": 1.4, "upper": 1.6},
                "verdict": "regression",
            },
        )
        (self.root / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(self.root), 1)
        combined["cases"][2]["verdict"] = "unchanged"
        (self.root / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(self.root), 0)
        (self.root / "paired.json").unlink()
        with self.assertRaises(ValueError):
            report.gate(self.root)

    def test_v4_unresolved_is_visible_and_never_fails_gate(self):
        self.swole(
            "kio",
            {"lock": (100, 120, (1.2, 0.9, 1.3))},
            base="c1",
            schema_version=4,
        )
        path = self.root / "swole" / "kio.json"
        data = json.loads(path.read_text())
        data["clock_resolution_ns"] = 100
        data["benchmarks"]["lock"]["change"].update(verdict="unresolved", reason="mixed_window")
        path.write_text(json.dumps(data))
        combined = report.paired(self.root, "c2")
        self.assertEqual(combined["cases"][0]["verdict"], "unresolved")
        self.assertEqual(combined["cases"][0]["reason"], "mixed_window")
        (self.root / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(self.root), 0)
        page = self.root / "paired-page.json"
        page.write_text(json.dumps({"sources": {"rust": combined}}))
        html = report.paired_section(page)
        self.assertIn('<details open class="flagged"><summary>Unresolved', html)
        self.assertIn("mixed_window", html)

    def test_paired_reports_must_share_one_base(self):
        self.swole("kio", {"lock": (None, 1, None)}, base="c1")
        self.swole("gst", {"catalog": (None, 1, None)})
        with self.assertRaises(ValueError):
            report.paired(self.root, "c2")

    def test_a_failed_pair_lists_its_head_and_fails_the_gate(self):
        # nightly.sh timed gst's head alone after its pair failed.
        self.swole("kio", {"lock": (100, 100, (1.0, 0.95, 1.05))}, base="c1")
        self.swole("gst", {"catalog": (None, 80, None)})
        (self.root / "unpaired").write_text("c1 gst\n")
        combined = report.paired(self.root, "c2")
        self.assertEqual(combined["base"], "c1")
        self.assertEqual(
            {case["name"]: case["verdict"] for case in combined["cases"]},
            {"rust/kio/lock": "unchanged", "rust/gst/catalog": "unpaired"},
        )
        (self.root / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(self.root), 1)
        # With every pair failed, the comparison still names the base.
        (self.root / "unpaired").write_text("c1 gst\nc1 kio\n")
        self.swole("kio", {"lock": (None, 100, None)})
        combined = report.paired(self.root, "c2")
        self.assertEqual((combined["base"], {case["verdict"] for case in combined["cases"]}), ("c1", {"unpaired"}))

    def test_paired_comparison_publishes_beside_the_trend(self):
        self.paired_reports()
        source = self.root / "inputs" / "bench-rust"
        source.mkdir(parents=True)
        (source / "report.json").write_text(json.dumps([{"name": "rust/kio/lock[4]", "unit": "ns", "value": 150}]))
        (source / "outcome.json").write_text('{"status":"success"}')
        (source / "paired.json").write_text(json.dumps(report.paired(self.root, "c2")))
        reports = self.root / "reports"
        report.prepare(self.root / "inputs", reports)
        self.history([])
        report.record(self.root / "history.json", reports / "report.json", "c2", "2026-10-02T08:00:00Z")
        site = self.root / "bench"
        report.index(self.root / "history.json", site, "c2", reports / "paired.json")
        page = (site / "index.html").read_text()
        self.assertIn("Regressions (1)", page)
        self.assertIn("Faster (1)", page)
        self.assertIn("Unchanged (1)", page)
        self.assertIn("Measured on one side only (2)", page)
        self.assertIn("bench-rust/rust/kio/lock[4]", page)
        self.assertIn("+40.0% to +60.0%", page)
        # The trend table still reads only its own rows.
        self.assertEqual(self.rows("c2")[1], {"bench-rust/rust/kio/lock[4]": "muted"})
        # A night without a finished comparison replaces the published one.
        (source / "outcome.json").write_text('{"status":"failure"}')
        report.prepare(self.root / "inputs", reports)
        report.index(self.root / "history.json", site, "c3", reports / "paired.json")
        self.assertIn("No paired comparison finished", (site / "index.html").read_text())
        self.assertEqual(json.loads((site / "paired.json").read_text()), {"sources": {}})

    def test_only_successful_sources_are_published(self):
        source = self.root / "bench-ffi"
        source.mkdir()
        entries = [
            {"name": "go/round", "unit": "MB/s", "value": 4},
            {"name": "go/round vs rust-ffi", "unit": "x", "value": 2},
        ]
        (source / "report.json").write_text(json.dumps(entries))
        (source / "outcome.json").write_text('{"status":"success"}')
        # Another nightly artifact with the same prefix and its own report schema.
        unrelated = self.root / "bench-browser"
        unrelated.mkdir()
        (unrelated / "report.json").write_text('{"samples": []}')
        failed = self.root / "bench-rust"
        failed.mkdir()
        (failed / "outcome.json").write_text('{"status":"failure"}')
        (failed / "report.json").write_text("not a usable report")
        output = self.root / "output"
        report.prepare(self.root, output)
        self.assertEqual(
            json.loads((output / "report.json").read_text()),
            [{**entry, "name": f"bench-ffi/{entry['name']}"} for entry in entries],
        )
        (source / "report.json").unlink()
        with self.assertRaises(ValueError):
            report.prepare(self.root, output)
        # With every source failed, no point is recorded but the table still rebuilds from history.
        (source / "outcome.json").write_text('{"status":"failure"}')
        report.prepare(self.root, output)
        self.assertEqual(json.loads((output / "report.json").read_text()), [])

    def source(self, name, entries, outcome="success", comparison=None):
        source = self.root / name
        source.mkdir()
        (source / "report.json").write_text(json.dumps(entries))
        (source / "outcome.json").write_text(json.dumps({"status": outcome}))
        if comparison is not None:
            (source / "paired.json").write_text(json.dumps(comparison))

    def test_imported_sizes_keep_the_measured_commit(self):
        commit = "a" * 40
        self.source("bench-size", [{"name": "size/cli", "unit": "bytes", "value": 42}])
        self.source("bench-js", [{"name": "js/x", "unit": "ns", "value": 1}])
        (self.root / "bench-size/origin.json").write_text(
            json.dumps({"commit": commit, "timestamp": "2026-10-08T08:00:00Z", "date": (START + 9 * DAY) * 1000})
        )
        reports = self.root / "reports"
        report.prepare(self.root, reports)
        name = "bench-size/size/cli"
        self.history([(f"base{i}", i, {name: 30}) for i in range(1, 8)], unit="bytes")
        history = self.root / "history.json"
        report.record(history, reports / "report.json", "c2", "2026-10-11T08:00:00Z")
        self.assertEqual(report.load(history)["series"][name]["points"][commit], 42)
        page = report.regressions(history, "c2", paired_path=reports / "paired.json")
        self.assertIn("Regressions (1)", page)
        self.assertNotIn("stale:", page)
        self.assertIn("stale: last measured 2026-10-10", report.regressions(history, "c2"))
        samples = json.loads(report.nightly_metrics(self.root))["samples"]
        self.assertEqual(samples[1]["commit"], commit)
        self.assertNotIn("size/cli", samples[0]["metrics"])

    def test_nightly_metrics_name_each_row_once_and_add_the_paired_base(self):
        base = "b" * 40
        self.source(
            "bench-rust",
            [{"name": "rust/kio/rs/kio/benches/lock.rs::wait_ns", "unit": "ns", "value": 150.123456789}],
            comparison={
                "base": base,
                "cases": [
                    {"name": "rust/kio/rs/kio/benches/lock.rs::wait_ns", "base_ns": 100, "verdict": "unchanged"},
                    {"name": "rust/kio/added", "base_ns": None, "verdict": "new"},
                ],
            },
        )
        self.source(
            "bench-rust-test",
            [
                {"name": "rust-test/moq-net/fanout/viewers=4/elapsed_ns", "unit": "ns", "value": 2e9},
                {"name": "rust-test/moq-net/fanout/viewers=4/lost_packets", "unit": "packets", "value": 0},
            ],
        )
        self.source("bench-size", [{"name": "size/moq-relay", "unit": "bytes", "value": 4}])
        self.source("bench-js", [{"name": "js/x", "unit": "ns", "value": 1}], outcome="failure")
        metrics = json.loads(report.nightly_metrics(self.root))
        self.assertEqual(
            metrics,
            {
                "units": {"time": "ns", "elapsed_ns": "ns", "lost_packets": "packets", "size": "bytes"},
                "samples": [
                    {
                        "metrics": {
                            "rust/kio/rs/kio/benches/lock.rs::wait_ns": {"time": {"value": 150.123}},
                            "rust-test/moq-net/fanout/viewers=4": {
                                "elapsed_ns": {"value": 2000000000},
                                "lost_packets": {"value": 0},
                            },
                            "size/moq-relay": {"size": {"value": 4}},
                        }
                    },
                    {"commit": base, "metrics": {"rust/kio/rs/kio/benches/lock.rs::wait_ns": {"time": {"value": 100}}}},
                ],
            },
        )
        # Sources are named apart only by their entries, so a name two sources share is refused.
        self.source("bench-rust-extra", [{"name": "size/moq-relay", "unit": "bytes", "value": 5}])
        with self.assertRaises(ValueError):
            report.nightly_metrics(self.root)
        for name in ("bench-rust-extra", "bench-rust", "bench-rust-test", "bench-size"):
            (self.root / name / "outcome.json").write_text('{"status":"failure"}')
        self.assertIsNone(report.nightly_metrics(self.root))

    def test_kixel_metrics_refuse_what_kixel_quest_would_not_read(self):
        entry = {"name": "rust/kio/lock", "unit": "ns", "value": 1}
        for head, bases in (
            ([entry], {"c1": [entry]}),
            ([{**entry, "name": "x" * 1025}], {}),
        ):
            with self.assertRaises(ValueError):
                report.kixel(head, bases)
        many = [{"name": f"rust/{index:0500}", "unit": "ns", "value": 1} for index in range(17000)]
        with self.assertRaises(ValueError):
            report.kixel(many, {})

    def history(self, runs, unit="ns", extend=False):
        """Store runs of (commit, day, {name: value}) in the compact history, oldest first."""
        path = self.root / "history.json"
        stored = report.load(path) if extend else {"commits": {}, "series": {}}
        for commit, day, values in runs:
            entries = [{"name": name, "unit": unit, "value": number} for name, number in values.items()]
            report.store(stored, commit, f"2026-10-{day:02}T08:00:00Z", (START + day * DAY) * 1000, entries)
        report.save(path, stored)

    def data_js(self, kind, runs):
        """Store runs of (commit, day, {name: value}) the way github-action-benchmark did on gh-pages."""
        unit = "MB/s" if kind == "rates" else "ns"
        entries = [
            {
                "commit": {"id": commit, "timestamp": f"2026-10-{day:02}T08:00:00Z", "message": "unused"},
                "date": (START + day * DAY) * 1000,
                "tool": "unused",
                "benches": [{"name": name, "unit": unit, "value": number} for name, number in values.items()],
            }
            for commit, day, values in runs
        ]
        path = self.root / "pages" / "bench" / kind / "data.js"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(report.DATA_PREFIX + json.dumps({"entries": {kind: entries}}, indent=2))
        return path

    def rows(self, commit=None):
        page = report.regressions(self.root / "history.json", commit, now=START + 31 * DAY)
        return page, dict(re.findall(r'<tr><td>([^<]*)<td>[^<]*<td>[^<]*<td class="(\w*)">', page))

    def test_migration_keeps_every_point_and_renames_moved_series(self):
        costs = self.data_js(
            "costs",
            [
                ("c1", 1, {"bench-rust-extra/rust/auth/verify": 100, "bench-rust-extra/rust/extra/x": 5}),
                ("c2", 2, {"bench-rust-standalone/rust/auth/verify": 101, "bench-rust-extra/rust/extra/x": 6}),
                # A re-run of c2 replaces the points it measured and keeps the rest.
                ("c2", 3, {"bench-rust-extra/rust/extra/x": 7}),
            ],
        )
        rates = self.data_js("rates", [("c2", 2, {"bench-a/rate": 50})])
        path = self.root / "history.json"
        report.migrate([costs, rates], path)
        series = report.history(path)
        self.assertEqual(
            {
                name: [(point["commit"], point["value"], point["unit"]) for point in points]
                for name, points in series.items()
            },
            {
                "bench-rust-standalone/rust/auth/verify": [("c1", 100, "ns"), ("c2", 101, "ns")],
                "bench-rust-extra/rust/extra/x": [("c1", 5, "ns"), ("c2", 7, "ns")],
                "bench-a/rate": [("c2", 50, "MB/s")],
            },
        )
        # Names and commit IDs are stored once, each series spanning only its own commits.
        stored = json.loads(path.read_text())
        self.assertEqual([commit["id"] for commit in stored["commits"]], ["c1", "c2"])
        self.assertEqual(stored["series"]["bench-a/rate"], {"unit": "MB/s", "first": 1, "values": [50]})

    def test_history_refuses_malformed_files_and_resets_a_changed_unit(self):
        path = self.root / "history.json"
        self.history([("c1", 1, {"bench-a/x": 1}), ("c2", 2, {"bench-a/x": 2})])
        stored = report.load(path)
        report.store(stored, "c3", "2026-10-03T08:00:00Z", 3, [{"name": "bench-a/x", "unit": "bytes", "value": 9}])
        report.save(path, stored)
        # The series starts over, and commits left without a value are dropped.
        self.assertEqual(
            json.loads(path.read_text())["series"], {"bench-a/x": {"unit": "bytes", "first": 0, "values": [9]}}
        )
        for broken in (
            {"version": 2, "commits": [], "series": {}},
            {
                "version": 1,
                "commits": [{"id": "c1", "timestamp": "2026-10-01T00:00:00Z", "date": 1}],
                "series": {"a": {"unit": "ns", "first": 1, "values": [1]}},
            },
            {"version": 1, "commits": [{"id": "c1", "timestamp": "2026-10-01T00:00:00Z", "date": 1}] * 2, "series": {}},
        ):
            path.write_text(json.dumps(broken))
            with self.assertRaises(ValueError):
                report.load(path)

    def test_flags_beyond_each_series_noise(self):
        steady = [100, 101, 99, 100, 102, 98, 100]
        noisy = [100, 140, 70, 120, 80, 130, 60]
        runs = [
            (
                f"c{day}",
                day,
                {
                    "bench-a/step": number,
                    "bench-a/noisy": loud,
                    "bench-a/zero": 0,
                    "bench-a/flat": 0,
                    "bench-a/drift": number,
                },
            )
            for day, (number, loud) in enumerate(zip(steady, noisy), 1)
        ]
        runs.append(
            (
                "c8",
                8,
                {
                    "bench-a/step": 120,
                    "bench-a/noisy": 150,
                    "bench-a/zero": 1,
                    "bench-a/flat": 0,
                    "bench-a/drift": 105,
                    "bench-a/short": 1,
                },
            )
        )
        self.history(runs)
        self.history(
            [(commit, day, {"bench-a/rate": 50 if commit == "c8" else 100}) for commit, day, _ in runs],
            unit="MB/s",
            extend=True,
        )
        page, rows = self.rows()
        self.assertEqual(
            rows,
            {
                "bench-a/step": "worse",
                "bench-a/rate": "worse",
                "bench-a/zero": "worse",
                "bench-a/noisy": "",
                "bench-a/flat": "",
                "bench-a/drift": "",
                "bench-a/short": "muted",
            },
        )
        # Worst first: the rate halved, the step rose a fifth, and a zero baseline sorts above both.
        self.assertLess(page.index("bench-a/zero"), page.index("bench-a/rate"))
        self.assertLess(page.index("bench-a/rate"), page.index("bench-a/step"))
        self.assertIn("Regressions (3)", page)
        self.assertIn("1 of 8 points", page)
        self.assertIn("+20.0%", page)

    def test_reruns_collapse_and_failed_sources_go_stale(self):
        runs = [(f"c{day}", day, {"bench-a/x": 100, "bench-a/retired": 100, "bench-b/y": 100}) for day in range(1, 8)]
        # A re-run records the same commit again; the earlier, regressed point must not count.
        runs += [
            ("c8", 8, {"bench-a/x": 200, "bench-a/retired": 100, "bench-b/y": 200}),
            ("c8", 9, {"bench-a/x": 100, "bench-a/retired": 100, "bench-b/y": 200}),
        ]
        self.history(runs)
        page, rows = self.rows()
        self.assertEqual(rows, {"bench-a/x": "", "bench-a/retired": "", "bench-b/y": "worse"})
        # bench-b failed on the next nightly, so its regression is not tonight's result,
        # and bench-a no longer measures the retired series.
        self.history(runs + [("c9", 10, {"bench-a/x": 100})])
        page, rows = self.rows()
        self.assertEqual(rows, {"bench-a/x": "", "bench-b/y": "muted"})
        self.assertIn("stale: last measured 2026-10-10 at c8, 22 days ago", page)
        self.assertIn("Regressions (0)", page)
        # When every source fails, the nightly commit has no point at all.
        page, rows = self.rows("c10")
        self.assertEqual(rows, {"bench-a/x": "muted", "bench-b/y": "muted"})

    def test_table_keeps_chart_urls_and_the_landing_page_lists_every_report(self):
        site = self.root / "site"
        self.history([])
        with self.assertRaises(ValueError):
            report.index(self.root / "history.json", site / "bench")
        self.history([("c1", 1, {"bench-a/<x>": 1})])
        report.index(self.root / "history.json", site / "bench")
        self.assertIn("bench-a/&lt;x&gt;", (site / "bench" / "index.html").read_text())
        for kind in ("costs", "rates"):
            self.assertIn("url=../", (site / "bench" / kind / "index.html").read_text())
        relays = site / "relays"
        relays.mkdir()
        (relays / "index.html").write_text("<title>Relay smoke</title>")
        report.root(site)
        landing = (site / "index.html").read_text()
        self.assertIn('<a href="bench/">MoQ benchmarks</a>', landing)
        self.assertIn('<a href="relays/">Relay smoke</a>', landing)
        self.assertTrue((site / ".nojekyll").exists())

    def test_writers_share_the_bucket_after_seeding_it_from_gh_pages_once(self):
        origin, checkout, bucket = self.root / "origin.git", self.root / "checkout", self.root / "bucket"
        bucket.mkdir()

        def git(*args, cwd=checkout):
            return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout

        git("init", "--bare", "-b", "main", str(origin), cwd=self.root)
        git("clone", str(origin), str(checkout), cwd=self.root)
        git("config", "user.name", "test")
        git("config", "user.email", "test@example.com")
        # The publishers run from the checkout they publish, as CI's does.
        (checkout / "sh" / "gh").mkdir(parents=True)
        for name in ("bench-report.py", "bench-publish.sh", "pages-publish.sh", "pages-migrate.sh", "pages-bucket.sh"):
            (checkout / "sh" / "gh" / name).write_bytes((ROOT / "sh" / "gh" / name).read_bytes())
            (checkout / "sh" / "gh" / name).chmod(0o755)
        git("add", ".")
        git("commit", "-m", "Source")
        head = git("rev-parse", "HEAD").strip()

        # gh-pages as the old writers left it.
        pages = self.root / "pages"
        self.data_js("costs", [("c1", 1, {"bench-a/x": 100})])
        self.data_js("rates", [("c1", 1, {"bench-a/rate": 5})])
        (pages / "bench" / "index.html").write_text("<title>MoQ benchmarks</title>old table")
        (pages / "relays").mkdir()
        (pages / "relays" / "index.html").write_text("<title>Relay smoke</title>")
        (pages / "relays" / "history.json").write_text("[1]")
        (pages / "index.html").write_text("old landing")
        git("init", "-b", "gh-pages", cwd=pages)
        git("add", ".", cwd=pages)
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", "pages", cwd=pages)
        git("push", str(origin), "gh-pages", cwd=pages)

        # A failed marker listing stops the seed rather than reading as "not migrated".
        broken = subprocess.run(
            ["bash", "sh/gh/pages-migrate.sh"],
            cwd=checkout,
            env=dict(os.environ, PAGES_BUCKET=str(self.root / "missing")),
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(broken.returncode, 0)
        self.assertNotIn("seeded", broken.stdout)
        env = dict(os.environ, PAGES_BUCKET=str(bucket))

        def run(*args):
            result = subprocess.run(["bash", *args], cwd=checkout, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

        reports = self.root / "reports"
        reports.mkdir()
        (reports / "report.json").write_text(json.dumps([{"name": "bench-a/x", "unit": "ns", "value": 120}]))
        (reports / "paired.json").write_text('{"sources": {}}')
        run("sh/gh/bench-publish.sh", str(reports), str(self.root / "site-1"))
        site = self.root / "site-1"
        # Tonight's point joins the migrated one, and the site holds every directory.
        points = report.history(bucket / "bench" / "history.json")["bench-a/x"]
        self.assertEqual([(point["commit"], point["value"]) for point in points], [("c1", 100), (head, 120)])
        self.assertIn("bench-a/x", (site / "bench" / "index.html").read_text())
        self.assertEqual((site / "relays" / "history.json").read_text(), "[1]")
        self.assertIn('<a href="relays/">Relay smoke</a>', (site / "index.html").read_text())
        self.assertFalse((site / "bench" / "costs" / "data.js").exists())
        self.assertFalse((bucket / "site" / "bench" / "costs" / "data.js").exists())
        self.assertEqual((bucket / "migrated").read_text().strip(), git("rev-parse", "gh-pages", cwd=pages).strip())

        # gh-pages changes after the seed are never copied again.
        (pages / "relays" / "history.json").write_text("[2]")
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-am", "late", cwd=pages)
        git("push", str(origin), "gh-pages", cwd=pages)
        relays = self.root / "relay-report"
        relays.mkdir()
        (relays / "index.html").write_text("<title>Relay smoke</title>new")
        (relays / "history.json").write_text("[1,3]")
        run("sh/gh/pages-publish.sh", "relays", str(relays), str(self.root / "site-2"))
        site = self.root / "site-2"
        self.assertEqual((site / "relays" / "history.json").read_text(), "[1,3]")
        self.assertEqual((bucket / "site" / "relays" / "history.json").read_text(), "[1,3]")
        self.assertIn("bench-a/x", (site / "bench" / "index.html").read_text())
        self.assertIn('<a href="bench/">MoQ benchmarks</a>', (site / "index.html").read_text())
        # A report replaces its whole directory, dropping files it no longer writes.
        (relays / "history.json").unlink()
        run("sh/gh/pages-publish.sh", "relays", str(relays), str(self.root / "site-3"))
        self.assertFalse((bucket / "site" / "relays" / "history.json").exists())


if __name__ == "__main__":
    unittest.main()
