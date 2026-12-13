#!/usr/bin/env python3
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import kuic


def report(rows):
    """A swole `--report` of `{name: (base, head)}`, either side None when only one has the row."""
    benchmarks = {}
    for name, (base, head) in rows.items():
        entry = {}
        if base is not None:
            entry["base"] = {"instructions": {"value": base, "unit": "instructions"}}
        if head is not None:
            entry["head"] = {"instructions": {"value": head, "unit": "instructions"}}
        benchmarks[name] = entry
    return {"benchmarks": benchmarks}


STREAMS = "rs/kuic/benches/streams.rs::send_write_size[window_64k/bytes_64]"
RECEIVE = "rs/kuic/benches/receive.rs::receive_lease[read/streams_256/packets_16]"
HANDSHAKE = "rs/kuic/benches/endpoint.rs::endpoint_handshake::plaintext"
SENT = "rs/kuic/benches/sent_packets.rs::typical_connection"
SCHEDULE = "rs/kuic/benches/streams.rs::schedule::pop[groups_1_queued_1]"


class Names(unittest.TestCase):
    def test_row_id_from_swole_name(self):
        self.assertEqual(kuic.row_id(STREAMS), "send_write_size[window_64k/bytes_64]")
        self.assertEqual(kuic.row_id(HANDSHAKE), "endpoint_handshake::plaintext")
        self.assertEqual(kuic.row_id(SENT), "typical_connection")

    def test_local_name_keeps_the_file(self):
        self.assertEqual(kuic.local(SCHEDULE), "streams.rs::schedule::pop[groups_1_queued_1]")
        self.assertEqual(kuic.local(SENT), "sent_packets.rs::typical_connection")

    def test_timing_rows_name_counted_targets(self):
        for name in kuic.TIMING_ROWS:
            self.assertIn(kuic.target(name), kuic.TARGETS)

    def test_target_from_swole_name(self):
        self.assertEqual(kuic.target(RECEIVE), "receive")


class FuzzFeature(unittest.TestCase):
    def test_each_tree_gets_its_own_spelling(self):
        for features, spelling in (('_fuzz = ["sim"]', "_fuzz"), ('fuzz = ["sim"]', "fuzz")):
            with tempfile.TemporaryDirectory() as directory:
                manifest = Path(directory) / "rs" / "kuic" / "Cargo.toml"
                manifest.parent.mkdir(parents=True)
                manifest.write_text(f'[package]\nname = "kuic"\n\n[features]\nsim = []\n{features}\n')
                self.assertEqual(kuic.fuzz_feature(Path(directory)), spelling)

    def test_this_tree_uses_the_private_spelling(self):
        self.assertEqual(kuic.fuzz_feature(Path(__file__).resolve().parent.parent), "_fuzz")


class Bounds(unittest.TestCase):
    def judge(self, rows, touched=frozenset()):
        return {kuic.row_id(r.name): r for r in kuic.rows(report(rows), set(touched))}

    def test_a_row_that_rose_is_reported_not_missed(self):
        result = self.judge({STREAMS: (1000, 1100), RECEIVE: (1000, 1000)})
        rose = result["send_write_size[window_64k/bytes_64]"]
        self.assertEqual(rose.bound, "reported")
        self.assertFalse(rose.miss)
        self.assertEqual(kuic.row_verdict(rose), "rose")
        self.assertEqual(kuic.row_verdict(result["receive_lease[read/streams_256/packets_16]"]), "ok")

    def test_a_faster_row_passes(self):
        row = self.judge({STREAMS: (1000, 500)})["send_write_size[window_64k/bytes_64]"]
        self.assertFalse(row.miss)
        self.assertEqual(kuic.row_verdict(row), "ok")

    def test_a_control_row_moves_only_with_its_code(self):
        untouched = self.judge({SENT: (1000, 1001), SCHEDULE: (1000, 1000)})
        self.assertTrue(untouched["typical_connection"].miss)
        self.assertEqual(kuic.row_verdict(untouched["typical_connection"]), "**miss**")
        self.assertFalse(untouched["schedule::pop[groups_1_queued_1]"].miss)
        touched = self.judge({SENT: (1000, 1005)}, {"sent_packets.rs::"})
        self.assertFalse(touched["typical_connection"].miss)
        self.assertEqual(touched["typical_connection"].bound, "reported")

    def test_rows_one_side_lacks_are_not_judged(self):
        result = self.judge({STREAMS: (None, 1000), RECEIVE: (1000, None)})
        self.assertEqual(result["send_write_size[window_64k/bytes_64]"].bound, "head only")
        self.assertEqual(result["receive_lease[read/streams_256/packets_16]"].bound, "removed")
        self.assertFalse(any(r.miss for r in result.values()))

    def test_no_rows_is_refused(self):
        with self.assertRaises(kuic.Refused):
            kuic.rows({"benchmarks": {}}, set())

    def test_touched_controls(self):
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/sent_packets.rs"]), {"sent_packets.rs::"})
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/slots.rs"]), {"sent_packets.rs::"})
        self.assertEqual(kuic.touched_controls(["Cargo.lock"]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["Cargo.toml"]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/mod.rs"]), set())

    def test_bench_only_commits(self):
        self.assertTrue(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/benches/common/mod.rs"]))
        self.assertFalse(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/src/lib.rs"]))
        self.assertFalse(kuic.bench_only([]))


NEGOTIATED = "rs/kuic/benches/endpoint.rs::endpoint_handshake::plaintext_negotiated"
NEGOTIATED4 = "rs/kuic/benches/endpoint.rs::endpoint_handshake::plaintext_negotiated4"
LEASE = "rs/kuic/benches/receive.rs::receive_lease_counted[read/streams_1/packets_2]"
LEASE_NEGOTIATED = "rs/kuic/benches/receive.rs::receive_lease_counted_negotiated[read/streams_1/packets_2]"
LEASE_NEGOTIATED4 = "rs/kuic/benches/receive.rs::receive_lease_counted_negotiated4[read/streams_1/packets_2]"
LEASE_BACKUP = "rs/kuic/benches/receive.rs::receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]"


class Negotiated(unittest.TestCase):
    def judge(self, rows):
        return {kuic.row_id(r.name): r for r in kuic.rows(report(rows), set())}

    def test_one_path_names(self):
        self.assertEqual(kuic.one_path(NEGOTIATED), HANDSHAKE)
        self.assertEqual(kuic.one_path(NEGOTIATED4), HANDSHAKE)
        self.assertEqual(kuic.one_path(LEASE_NEGOTIATED), LEASE)
        self.assertEqual(kuic.one_path(LEASE_NEGOTIATED4), LEASE)
        self.assertEqual(kuic.one_path(LEASE_BACKUP), LEASE)
        self.assertIsNone(kuic.one_path(HANDSHAKE))
        self.assertIsNone(kuic.one_path(LEASE))

    def test_the_four_path_handshake_has_its_own_budget(self):
        # Within its own budget, over the one every other negotiated row shares
        result = self.judge({HANDSHAKE: (1000, 1000), NEGOTIATED4: (None, 1300)})
        self.assertFalse(result["endpoint_handshake::plaintext_negotiated4"].miss)
        result = self.judge({HANDSHAKE: (1000, 1000), NEGOTIATED4: (None, 1351)})
        self.assertTrue(result["endpoint_handshake::plaintext_negotiated4"].miss)

    def test_a_count_exactly_at_its_budget_is_inside_it(self):
        # 35% of this one-path count is a whole number, which a float product lands just under
        result = self.judge({HANDSHAKE: (10485780, 10485780), NEGOTIATED4: (None, 14155803)})
        self.assertFalse(result["endpoint_handshake::plaintext_negotiated4"].miss)
        result = self.judge({HANDSHAKE: (10485780, 10485780), NEGOTIATED4: (None, 14155804)})
        self.assertTrue(result["endpoint_handshake::plaintext_negotiated4"].miss)

    def test_a_four_path_packet_row_keeps_the_per_packet_budget(self):
        result = self.judge({LEASE: (1000, 1000), LEASE_NEGOTIATED4: (None, 1081)})
        self.assertTrue(result["receive_lease_counted_negotiated4[read/streams_1/packets_2]"].miss)
        result = self.judge({LEASE: (1000, 1000), LEASE_NEGOTIATED4: (None, 1080)})
        self.assertFalse(result["receive_lease_counted_negotiated4[read/streams_1/packets_2]"].miss)

    def test_a_row_with_a_backup_open_keeps_the_per_packet_budget(self):
        result = self.judge({LEASE: (1000, 1000), LEASE_BACKUP: (None, 1081)})
        self.assertTrue(result["receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]"].miss)
        result = self.judge({LEASE: (1000, 1000), LEASE_BACKUP: (None, 1080)})
        self.assertFalse(result["receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]"].miss)

    def test_a_negotiated_row_pairs_with_its_one_path_row_at_the_head(self):
        result = self.judge({HANDSHAKE: (1000, 1005), NEGOTIATED: (None, 1085)})
        row = result["endpoint_handshake::plaintext_negotiated"]
        self.assertEqual(row.paired.head, 1005)
        self.assertEqual(row.bound, "paired (below)")
        self.assertFalse(row.miss)
        self.assertIsNone(result["endpoint_handshake::plaintext"].paired)

    def test_a_negotiated_row_is_held_to_its_pair_not_the_merge_base(self):
        # Ten times its base, and within the budget of its pair at the head
        result = self.judge({LEASE: (1000, 10_000), LEASE_NEGOTIATED: (1000, 10_800)})
        self.assertFalse(result["receive_lease_counted_negotiated[read/streams_1/packets_2]"].miss)

    def test_a_negotiated_row_over_the_budget_misses(self):
        result = self.judge({HANDSHAKE: (1000, 1000), NEGOTIATED: (None, 1081)})
        self.assertTrue(result["endpoint_handshake::plaintext_negotiated"].miss)
        self.assertFalse(result["endpoint_handshake::plaintext"].miss)

    def test_a_negotiated_row_without_its_pair_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "no one-path row"):
            self.judge({NEGOTIATED: (None, 1100)})
        with self.assertRaisesRegex(kuic.Refused, "no one-path row"):
            self.judge({HANDSHAKE: (1000, None), NEGOTIATED: (None, 1100)})

    def test_a_removed_negotiated_row_reads_removed(self):
        rows = self.judge({HANDSHAKE: (1000, 1000), NEGOTIATED: (1100, None)})
        row = rows["endpoint_handshake::plaintext_negotiated"]
        self.assertEqual(row.bound, "removed")
        self.assertIsNone(row.paired)
        self.assertFalse(row.miss)

    def test_the_table_reports_each_ratio(self):
        counted = kuic.rows(report({HANDSHAKE: (1000, 1000), NEGOTIATED: (None, 1056)}), set())
        sides = kuic.Sides(base="a" * 40, counted="a" * 40, head="b" * 40, dirty=False)
        # The host line reads /proc/cpuinfo, which only Linux has
        with mock.patch.object(kuic, "host", return_value="host"):
            text = kuic.markdown(sides, counted, {}, None, [], [], "bench/kuic.py count")
        self.assertIn(
            "| endpoint: endpoint_handshake::plaintext_negotiated | 1000 | 1056 | +5.60% | ≤ +8.00% | ok |", text
        )

    def test_the_table_flags_a_row_that_rose(self):
        counted = kuic.rows(report({STREAMS: (1000, 1100)}), set())
        sides = kuic.Sides(base="a" * 40, counted="a" * 40, head="b" * 40, dirty=False)
        with mock.patch.object(kuic, "host", return_value="host"):
            text = kuic.markdown(sides, counted, {}, None, [], [], "bench/kuic.py count")
        self.assertIn(
            "| streams: send_write_size[window_64k/bytes_64] | 1000 | 1100 | +10.00% | reported | rose |", text
        )


class Environment(unittest.TestCase):
    def environment(self, paths):
        """`environment()` in an environment holding only `paths`, so nothing a developer exported (a
        wrapper, encoded flags) is refused first."""
        env = {"HOME": kuic.os.environ.get("HOME", "/")}
        if paths is not None:
            env["KUIC_BENCH_MAX_PATHS"] = paths
        with mock.patch.dict(kuic.os.environ, env, clear=True):
            return kuic.environment()

    def test_a_limit_on_both_ends_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "negotiates multipath on every row"):
            self.environment("1")

    def test_a_limit_on_one_end_or_none_counts(self):
        for paths in ("server:1", "client:1", "server:255", None):
            self.assertEqual(self.environment(paths).get("KUIC_BENCH_MAX_PATHS"), paths)

    def test_a_count_the_benches_cannot_read_is_refused_before_building(self):
        for paths in ("server:0", "client:256", "server:x", "client:", "server:-1"):
            with self.assertRaisesRegex(kuic.Refused, "from 1 to 255", msg=paths):
                self.environment(paths)
        with self.assertRaisesRegex(kuic.Refused, "neither"):
            self.environment("peer:1")


class Hardware(unittest.TestCase):
    def test_perf_counts(self):
        text = "# started\n\n100,,instructions:u,10,100.00,,\n150,,cycles:u,10,100.00,,\n"
        self.assertEqual(
            kuic.parse_perf(text, ("instructions:u", "cycles:u")), {"instructions:u": 100.0, "cycles:u": 150.0}
        )

    def test_a_multiplexed_event_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "multiplexed"):
            kuic.parse_perf("100,,instructions:u,10,83.33,,\n", ("instructions:u",))

    def test_an_uncounted_event_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "could not count"):
            kuic.parse_perf("<not counted>,,ic_cache_fill_l2:u,0,0.00,,\n", ("ic_cache_fill_l2:u",))
        with self.assertRaisesRegex(kuic.Refused, "no count"):
            kuic.parse_perf("", ("cycles:u",))

    def test_a_figure_misses_only_outside_its_aa(self):
        inside = kuic.Figure("row", "cpi", base=[1.00, 1.04], head=[1.02, 1.03])
        self.assertAlmostEqual(inside.noise, 0.04)
        self.assertFalse(inside.miss)
        outside = kuic.Figure("row", "cpi", base=[1.00, 1.01], head=[1.10, 1.11])
        self.assertTrue(outside.miss)
        self.assertFalse(kuic.Figure("row", "reported", base=[1.0, 1.0], head=[2.0, 2.0], judged=False).miss)

    def test_cpu_lists(self):
        self.assertEqual(kuic.cpus("0-3,8,10-11\n"), {0, 1, 2, 3, 8, 10, 11})
        self.assertEqual(kuic.cpus("\n"), set())

    def test_relay_cases(self):
        metric = lambda low, high, status: {  # noqa: E731
            "metrics": {"cpu_us_per_frame": {"delta_pct": (low + high) / 2, "range_pct": [low, high], "status": status}}
        }
        output = "\n".join(
            [
                "Relay workloads: paired base/current",
                "chat-quic: " + json.dumps(metric(1.0, 3.0, "consistent sign")),
                "fanout-quic: " + json.dumps(metric(-1.0, 2.0, "sign varies across pairs")),
            ]
        )
        cases = kuic.relay_cases(output)
        self.assertEqual(cases, {"chat-quic": (2.0, 1.0, 3.0, True), "fanout-quic": (0.5, -1.0, 2.0, False)})
        with self.assertRaises(kuic.Refused):
            kuic.relay_cases("nothing\n")
        unavailable = {"metrics": {"cpu_us_per_frame": {"delta_pct": None, "status": "unavailable: no host samples"}}}
        with self.assertRaisesRegex(kuic.Refused, "unavailable"):
            kuic.relay_cases("chat-quic: " + json.dumps(unavailable))

    def test_timed_rows_miss_only_when_swole_finds_them_slower(self):
        def benchmark(verdict):
            side = {"time": {"value": 100.0, "unit": "ns"}}
            change = {"value": 1.0, "lower": 0.99, "upper": 1.01, "verdict": verdict}
            return {"base": side, "head": side, "change": change}

        verdicts = ["slower"] + ["unchanged"] * (len(kuic.TIMING_ROWS) - 1)
        report = {"benchmarks": {name: benchmark(v) for name, v in zip(kuic.TIMING_ROWS, verdicts)}}
        self.assertEqual([t.miss for t in kuic.timed(report)], [v == "slower" for v in verdicts])
        del report["benchmarks"][kuic.TIMING_ROWS[0]]["change"]["verdict"]
        with self.assertRaisesRegex(kuic.Refused, "no change with a verdict"):
            kuic.timed(report)

    def test_a_relay_case_misses_only_past_its_aa(self):
        rounds = {"chat-quic": (2.0, 1.0, 3.0, True), "fanout-quic": (6.0, 5.0, 7.0, True)}
        aa = {"chat-quic": (0.0, -2.5, 1.0, False), "fanout-quic": (0.0, -1.0, 2.0, False)}
        judged = {c[0]: (c[4], c[5]) for c in kuic.judge_relay(rounds, aa)}
        self.assertEqual(judged, {"chat-quic": (2.5, False), "fanout-quic": (2.0, True)})
        with self.assertRaisesRegex(kuic.Refused, "A/A has no"):
            kuic.judge_relay(rounds, {"chat-quic": aa["chat-quic"]})


class Attribution(unittest.TestCase):
    def test_callgrind_annotate_functions(self):
        text = """\
--------------------------------------------------------------------------------
Ir                 file:function
--------------------------------------------------------------------------------
1,234,567 (100.0%)  PROGRAM TOTALS
  355,872 (28.8%)  ???:kuic::connection::streams::send::synthetic_regression [/x/streams-1]
   48,048 ( 3.9%)  ???:<kuic::connection::streams::send::Stream>::poll_write::<&[u8]> [/x/streams-1]
      442 ( 0.0%)  ???:0x00000000052ea6c0 [/x/streams-1]
"""
        self.assertEqual(
            kuic.functions(text),
            {
                "kuic::connection::streams::send::synthetic_regression": 355872,
                "<kuic::connection::streams::send::Stream>::poll_write::<&[u8]>": 48048,
                "0x00000000052ea6c0": 442,
            },
        )


if __name__ == "__main__":
    unittest.main()
