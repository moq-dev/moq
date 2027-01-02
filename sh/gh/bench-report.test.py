"""Nightly reports accept measurements, refuse malformed data, and flag regressions."""

import importlib.util
import json
import re
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path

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

    def swole(self, label, benchmarks, base=None, schema_version=3, **extra):
        """Write a label's swole `--report` with {name: (base_ns, head_ns, change_spec)}."""
        report = {
            "schema_version": schema_version,
            "mode": "bench",
            "fingerprint": "x86_64-1a2b3c4d5e6f",
            "host": [],
            **extra,
        }
        if base is not None:
            report["base"] = base
        report["benchmarks"] = {}
        for name, (base_ns, head_ns, change) in benchmarks.items():
            entry = {"threaded": False}
            for side, time in (("base", base_ns), ("head", head_ns)):
                if time is not None:
                    entry[side] = {"time": {"value": time, "unit": "ns"}, "user time": {"value": time, "unit": "ns"}}
            if isinstance(change, tuple):
                entry["change"] = dict(zip(("value", "lower", "upper"), change), unit="head/base")
            elif change is not None:
                entry["change"] = change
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
        # Schema 2-6 reports remain accepted alongside one another.
        for schema_version in (2, 3, 4, 5, 6):
            self.swole("kio", {"rs/kio/benches/lock.rs::lock[4]": (None, 20, None)}, schema_version=schema_version)
            self.assertEqual(len(report.rust(self.root)), 1)
        # A label whose every benchmark is missing at this commit fails, as do other reports.
        self.swole("uring-udp_uring", {"rs/moq-uring/benches/udp_uring.rs::send": (5, None, None)})
        with self.assertRaises(ValueError):
            report.rust(self.root)
        for data in (
            {"schema_version": 1, "mode": "bench"},
            {"schema_version": 7, "mode": "bench"},
            {"schema_version": True, "mode": "bench"},
            {"schema_version": 2, "mode": "sim"},
            {"schema_version": 3, "mode": "sim"},
            {"schema_version": 6, "mode": "sim"},
            [],
        ):
            (self.root / "swole" / "uring-udp_uring.json").write_text(json.dumps(data))
            with self.assertRaises(ValueError):
                report.rust(self.root)

    def paired_reports(self):
        self.swole(
            "kio",
            {
                "lock[4]": (100, 150, (1.5, 1.4, 1.6)),
                # Slower beyond the threshold, but its interval reaches back inside it: inconclusive.
                "lock[1]": (100, 112, (1.12, 1.05, 1.19)),
                # Interval wholly within +-10%: unchanged.
                "lock[0]": (100, 102, (1.02, 0.96, 1.08)),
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
                "rust/kio/lock[1]": "inconclusive",
                "rust/kio/lock[0]": "unchanged",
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
        combined["cases"][2]["verdict"] = "inconclusive"
        (self.root / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(self.root), 0)
        (self.root / "paired.json").unlink()
        with self.assertRaises(ValueError):
            report.gate(self.root)

    def test_v4_unresolved_is_visible_and_never_fails_gate(self):
        self.swole(
            "kio",
            {
                "lock": (
                    100,
                    120,
                    {
                        "value": 1.2,
                        "lower": 0.9,
                        "upper": 1.3,
                        "unit": "head/base",
                        "verdict": "unresolved",
                        "reason": "mixed_window",
                    },
                )
            },
            base="c1",
            schema_version=4,
            clock_resolution_ns=100,
        )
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

    def test_v6_verdicts_reasons_and_mixed_schema_pipeline(self):
        # Mix a retained v3 report alongside a v6 report covering inconclusive and all v6 unresolved reasons.
        self.swole(
            "gst",
            {
                "legacy_unchanged": (100, 101, (1.01, 0.97, 1.05)),
                "legacy_faster": (100, 80, (0.8, 0.75, 0.85)),
            },
            base="c1",
            schema_version=3,
        )
        self.swole(
            "kio",
            {
                "wide_crossing": (
                    100,
                    108,
                    {"value": 1.08, "lower": 0.99, "upper": 1.15, "unit": "head/base", "verdict": "inconclusive"},
                ),
                "tight_swole_inconclusive": (
                    100,
                    102,
                    {"value": 1.02, "lower": 0.99, "upper": 1.05, "unit": "head/base", "verdict": "inconclusive"},
                ),
                "switched_timer": (
                    100,
                    125,
                    {"verdict": "unresolved", "reason": "timer_changed"},
                ),
                "changed_throughput": (
                    100,
                    140,
                    {
                        "value": 1.4,
                        "lower": 1.3,
                        "upper": 1.5,
                        "unit": "head/base",
                        "verdict": "unresolved",
                        "reason": "throughput_changed",
                    },
                ),
                "short_call": (
                    50,
                    55,
                    {
                        "value": 1.1,
                        "lower": 0.95,
                        "upper": 1.25,
                        "unit": "head/base",
                        "verdict": "unresolved",
                        "reason": "short_per_call_window",
                    },
                ),
            },
            base="c1",
            schema_version=6,
            clock_resolution_ns=1,
            clock_overhead_ns=18,
        )
        entries = report.rust(self.root)
        combined = report.paired(self.root, "c2")
        by_name = {case["name"]: case for case in combined["cases"]}
        self.assertEqual(by_name["rust/gst/legacy_unchanged"]["verdict"], "unchanged")
        self.assertEqual(by_name["rust/gst/legacy_faster"]["verdict"], "faster")
        self.assertEqual(by_name["rust/kio/wide_crossing"]["verdict"], "inconclusive")
        self.assertEqual(by_name["rust/kio/tight_swole_inconclusive"]["verdict"], "unchanged")
        self.assertEqual(by_name["rust/kio/switched_timer"]["verdict"], "unresolved")
        self.assertEqual(by_name["rust/kio/switched_timer"]["reason"], "timer_changed")
        self.assertNotIn("change", by_name["rust/kio/switched_timer"])
        self.assertEqual(by_name["rust/kio/changed_throughput"]["verdict"], "unresolved")
        self.assertEqual(by_name["rust/kio/changed_throughput"]["reason"], "throughput_changed")
        self.assertEqual(by_name["rust/kio/changed_throughput"]["change"]["value"], 1.4)
        self.assertEqual(by_name["rust/kio/short_call"]["verdict"], "unresolved")
        self.assertEqual(by_name["rust/kio/short_call"]["reason"], "short_per_call_window")

        # Full pipeline: prepare -> record -> index -> gate.
        source = self.root / "inputs" / "bench-rust"
        source.mkdir(parents=True)
        (source / "report.json").write_text(json.dumps(entries))
        (source / "outcome.json").write_text('{"status":"success"}')
        (source / "paired.json").write_text(json.dumps(combined))
        self.assertEqual(report.gate(source), 0)
        reports = self.root / "reports"
        report.prepare(self.root / "inputs", reports)
        self.history([])
        report.record(self.root / "history.json", reports / "report.json", "c2", "2026-10-02T08:00:00Z")
        site = self.root / "bench"
        report.index(self.root / "history.json", site, "c2", reports / "paired.json")
        page = (site / "index.html").read_text()
        self.assertIn("<details><summary>Inconclusive (1)</summary>", page)
        self.assertIn("<details><summary>Unchanged (2)</summary>", page)
        self.assertIn('<details open class="flagged"><summary>Unresolved (3)</summary>', page)
        self.assertIn("unresolved (timer_changed)<td>-", page)
        self.assertIn("unresolved (throughput_changed)<td>+30.0% to +50.0%", page)
        self.assertIn("unresolved (short_per_call_window)<td>-5.0% to +25.0%", page)

    def test_v6_rejects_unknown_verdicts_reasons_and_malformed_numbers(self):
        # Malformed top-level clock fields fail closed.
        for field in ("clock_resolution_ns", "clock_overhead_ns"):
            for bad in (True, False, None, -1, float("nan"), float("inf"), "18"):
                self.swole("kio", {"lock": (None, 10, None)}, schema_version=6, **{field: bad})
                with self.assertRaises(ValueError, msg=f"{field}={bad!r}"):
                    report.rust(self.root)

        # Invalid verdicts, reasons, missing verdict on v4+, and bad/partial/inverted bounds.
        bad_changes = [
            (4, {"value": 1.0, "lower": 0.9, "upper": 1.1}),  # missing verdict on v4+
            (6, {"value": 1.0, "lower": 0.9, "upper": 1.1, "verdict": "mystery"}),
            (6, {"value": 1.0, "lower": 0.9, "upper": 1.1, "verdict": None}),
            (6, {"value": 1.0, "lower": 0.9, "upper": 1.1, "verdict": "unresolved"}),  # missing reason
            (6, {"value": 1.0, "lower": 0.9, "upper": 1.1, "verdict": "unresolved", "reason": "mystery"}),
            (6, {"value": 1.0, "lower": 0.9, "upper": 1.1, "verdict": "unchanged", "reason": "mixed_window"}),
            (6, {"verdict": "unresolved", "reason": "throughput_changed"}),  # missing bounds
            (6, {"verdict": "unresolved", "reason": "mixed_window"}),  # missing bounds
            (6, {"verdict": "unresolved", "reason": "timer_changed", "value": 1.0}),  # partial bounds
            (6, {"verdict": "unresolved", "reason": "timer_changed", "value": True, "lower": 0.9, "upper": 1.1}),
            (6, {"verdict": "inconclusive", "value": 1.0, "lower": 1.2, "upper": 0.8}),  # lower > upper
            (6, {"verdict": "inconclusive", "value": float("nan"), "lower": 0.9, "upper": 1.1}),
            (6, {"verdict": "inconclusive", "value": float("inf"), "lower": 0.9, "upper": 1.1}),
            (6, {"verdict": "inconclusive", "value": -1.0, "lower": 0.9, "upper": 1.1}),
            (6, {"verdict": "inconclusive", "value": 1.0, "lower": True, "upper": 1.1}),
            (6, {"verdict": "inconclusive", "value": 1.0, "lower": 0.9}),  # missing upper
            (6, "not-a-dict"),
        ]
        for schema_version, change in bad_changes:
            self.swole("kio", {"lock": (100, 100, change)}, base="c1", schema_version=schema_version)
            with self.assertRaises(ValueError, msg=f"v{schema_version}: {change!r}"):
                report.paired(self.root, "c2")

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
        self.assertIn("Inconclusive (1)", page)
        self.assertIn("Unchanged (1)", page)
        self.assertIn("Measured on one side only (2)", page)
        self.assertIn("bench-rust/rust/kio/lock[4]", page)
        self.assertIn("+40.0% to +60.0%", page)
        # The trend table still reads only its own rows.
        self.assertEqual(self.rows("c2")[1], {"bench-rust/rust/kio/lock[4]": "muted"})
        # An unpaired run replaces the published comparison and drops its section.
        (source / "outcome.json").write_text('{"status":"failure"}')
        report.prepare(self.root / "inputs", reports)
        report.index(self.root / "history.json", site, "c3", reports / "paired.json")
        self.assertNotIn("Paired comparison", (site / "index.html").read_text())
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
        self.source("bench-size", [{"name": "size/js/net/raw", "unit": "bytes", "value": 42}])
        self.source("bench-js", [{"name": "js/x", "unit": "ns", "value": 1}])
        (self.root / "bench-size/origin.json").write_text(
            json.dumps({"commit": commit, "timestamp": "2026-10-08T08:00:00Z", "date": (START + 9 * DAY) * 1000})
        )
        reports = self.root / "reports"
        report.prepare(self.root, reports)
        name = "bench-size/size/js/net/raw"
        self.history([(f"base{i}", i, {name: 30}) for i in range(1, 8)], unit="bytes")
        history = self.root / "history.json"
        report.record(history, reports / "report.json", "c2", "2026-10-11T08:00:00Z")
        self.assertEqual(report.load(history)["series"][name]["points"][commit], 42)
        page, samples = report.regressions(history, "c2", paired_path=reports / "paired.json")
        self.assertEqual(
            samples["size/js/net/raw"],
            {
                "series": name,
                "value": 42,
                "unit": "bytes",
                "commit_recorded": "2026-10-10",
                "commit": commit,
                "stale": False,
            },
        )
        self.assertIn("Regressions (1)", page)
        self.assertNotIn("stale:", page)
        page, samples = report.regressions(history, "c2")
        self.assertTrue(samples["size/js/net/raw"]["stale"])
        self.assertIn("stale: last measured 2026-10-10", page)
        samples = json.loads(report.nightly_metrics(self.root))["samples"]
        self.assertEqual(samples[1]["commit"], commit)
        self.assertNotIn("size/js/net/raw", samples[0]["metrics"])

        # A weekly run at the imported commit shares its recording date with the earlier size sample.
        report.record(history, reports / "report.json", commit, "2026-10-08T08:00:00Z", (START + 11 * DAY) * 1000)
        page, samples = report.regressions(history, commit, paired_path=reports / "paired.json")
        self.assertEqual(samples["size/js/net/raw"]["commit_recorded"], "2026-10-12")
        self.assertIn("Commit recorded (UTC)", page)
        self.assertIn(f'/commit/{commit}">2026-10-12</a>', page)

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

    def rows(self, commit=None):
        page, _ = report.regressions(self.root / "history.json", commit, now=START + 31 * DAY)
        return page, dict(re.findall(r'<tr><td>([^<]*)<td>[^<]*<td>[^<]*<td class="(\w*)">', page))

    def test_headline_is_a_subset_of_active_history(self):
        site = self.root / "bench"
        archive = "size/release/moq-cli-x86_64-unknown-linux-gnu/moq-cli-x86_64-unknown-linux-gnu.tar.gz"
        self.history(
            [
                ("old", 1, {"bench-size/size/js/watch/raw": 700}),
                (
                    "size",
                    2,
                    {
                        "bench-size/size/js/watch/gzip": 230,
                        "bench-size/size/js/watch/brotli": 200,
                        "bench-size/size/js/watch/cmaf/raw": 60,
                        f"bench-size/{archive}": 12345678,
                    },
                ),
            ],
            unit="bytes",
        )
        quality = "video-quality/encode/openh264/screen/vmaf_mean"
        self.history([("head", 3, {f"bench-video-quality/{quality}": 95.5879})], unit="vmaf", extend=True)
        relay = (
            "rust/relay/rs/moq-relay/benches/session.rs::session_delivery_scale"
            "[moq-lite-07/relays=1/publishers=256/broadcasts=1/viewers=256/watch=1/frame=64]"
        )
        fanout = "rust/net-session/rs/moq-net/benches/session.rs::session_fanout_threads[moq-lite-07/workers=1]"
        self.history(
            [
                (
                    "head",
                    3,
                    {
                        f"bench-rust-relay/{relay}": 61234567,
                        f"bench-rust-session/{fanout}": 4010000,
                        "bench-browser/media": 123,
                    },
                )
            ],
            extend=True,
        )
        report.index(self.root / "history.json", site)
        samples = json.loads((site / "headline.json").read_text())
        self.assertEqual(set(samples), {"size/js/watch/gzip", "size/js/watch/brotli", archive, relay, fanout, quality})
        self.assertEqual(samples[relay]["value"], 61234567)
        self.assertEqual(samples[relay]["unit"], "ns")
        self.assertEqual(samples[quality]["value"], 95.5879)
        self.assertFalse(samples[quality]["stale"])
        self.assertTrue(samples[archive]["stale"])
        page = (site / "index.html").read_text()
        headline, trend = page.split("Regression report")
        for text in (
            "Headline Scorecard",
            "headline.json",
            "watch<td>-<td>230<td>200",
            "12,345,678",
            'stale · <a href="https://github.com/moq-dev/moq/commit/size">2026-10-03',
            "61.23 ms",
            "4.01 ms",
            "95.59",
        ):
            self.assertIn(text, headline)
        self.assertIn(relay, trend)
        self.assertIn("watch/cmaf/raw", trend)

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
        page = (site / "bench" / "index.html").read_text()
        self.assertIn("No headline measurements available.", page)
        self.assertEqual(json.loads((site / "bench" / "headline.json").read_text()), {})
        self.assertIn("bench-a/&lt;x&gt;", page)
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


if __name__ == "__main__":
    unittest.main()
