#!/usr/bin/env python3
import json
import unittest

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


STREAMS = "rs/kuic/benches/streams.rs::benches::bench_write_size::send_write_size::window_64k[bytes_64]"
RECEIVE = "rs/kuic/benches/receive.rs::benches::bench_lease::receive_lease::read/streams_256[packets_16]"
HANDSHAKE = "rs/kuic/benches/endpoint.rs::benches::bench_handshake::endpoint_handshake::plaintext"
SENT = "rs/kuic/benches/sent_packets.rs::group::benches::sent_packets/bulk_sender"
SCHEDULE = "rs/kuic/benches/streams.rs::benches::bench_schedule::schedule::pop[groups_1_queued_1]"


class Names(unittest.TestCase):
    def test_criterion_id_from_swole_name(self):
        self.assertEqual(kuic.criterion_id(STREAMS), "send_write_size/window_64k/bytes_64")
        self.assertEqual(kuic.criterion_id(RECEIVE), "receive_lease/read/streams_256/packets_16")
        self.assertEqual(kuic.criterion_id(HANDSHAKE), "endpoint_handshake/plaintext")
        self.assertEqual(kuic.criterion_id(SENT), "sent_packets/bulk_sender")

    def test_target_from_swole_name(self):
        self.assertEqual(kuic.target(RECEIVE), "receive")


class Bounds(unittest.TestCase):
    def judge(self, rows, touched=frozenset()):
        return {kuic.criterion_id(r.name): r for r in kuic.rows(report(rows), set(touched))}

    def test_a_row_over_one_percent_misses(self):
        result = self.judge({STREAMS: (1000, 1011), RECEIVE: (1000, 1010)})
        self.assertTrue(result["send_write_size/window_64k/bytes_64"].miss)
        self.assertFalse(result["receive_lease/read/streams_256/packets_16"].miss)

    def test_a_faster_row_passes(self):
        self.assertFalse(self.judge({STREAMS: (1000, 500)})["send_write_size/window_64k/bytes_64"].miss)

    def test_a_control_row_moves_only_with_its_code(self):
        untouched = self.judge({SENT: (1000, 1001), SCHEDULE: (1000, 1000)})
        self.assertTrue(untouched["sent_packets/bulk_sender"].miss)
        self.assertFalse(untouched["schedule/pop/groups_1_queued_1"].miss)
        touched = self.judge({SENT: (1000, 1005)}, {"sent_packets/"})
        self.assertFalse(touched["sent_packets/bulk_sender"].miss)
        self.assertEqual(touched["sent_packets/bulk_sender"].bound, "≤ +1.00%")

    def test_rows_one_side_lacks_are_not_judged(self):
        result = self.judge({STREAMS: (None, 1000), RECEIVE: (1000, None)})
        self.assertEqual(result["send_write_size/window_64k/bytes_64"].bound, "head only")
        self.assertEqual(result["receive_lease/read/streams_256/packets_16"].bound, "removed")
        self.assertFalse(any(r.miss for r in result.values()))

    def test_no_rows_is_refused(self):
        with self.assertRaises(kuic.Refused):
            kuic.rows({"benchmarks": {}}, set())

    def test_touched_controls(self):
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/sent_packets.rs"]), {"sent_packets/"})
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/slots.rs"]), {"sent_packets/"})
        self.assertEqual(kuic.touched_controls(["Cargo.lock"]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["Cargo.toml"]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/mod.rs"]), set())

    def test_bench_only_commits(self):
        self.assertTrue(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/benches/common/mod.rs"]))
        self.assertFalse(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/src/lib.rs"]))
        self.assertFalse(kuic.bench_only([]))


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
