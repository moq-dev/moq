import contextlib
import importlib.util
import io
import json
import pathlib
import random
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("pcr_timing", pathlib.Path(__file__).with_name("pcr-timing.py"))
timing = importlib.util.module_from_spec(spec)
spec.loader.exec_module(timing)


class Schedule(unittest.TestCase):
    def check(self, first_null=20, unpadded_s=None):
        scan = types.SimpleNamespace(
            pcr=[(index, i * 1_080_000) for i, index in enumerate([0, 10, 20, 120, 220, 320])],
            first_null=first_null,
            new_base=set(),
            pcr_pid=256,
            other_pcr_pids=set(),
        )
        args = types.SimpleNamespace(
            mux_rate=3_760_000, schedule_pct_min=99, schedule_tolerance_pct=1, unpadded_s=unpadded_s
        )
        return timing.check_schedule(scan, args)

    def test_unpadded_start_is_graded(self):
        result = self.check()
        self.assertFalse(result[2], result)
        self.assertEqual(result[4]["count"], 5)

    def test_an_allowed_unpadded_start_is_not_graded(self):
        result = self.check(unpadded_s=0.08)
        self.assertTrue(result[2], result)
        self.assertEqual(result[4]["count"], 3)
        self.assertEqual(result[4]["unpadded_s"], 0.08)
        # Padded from the first slot: nothing is left out.
        self.assertFalse(self.check(first_null=0, unpadded_s=0.08)[2])

    def test_position_leaves_out_an_allowed_unpadded_start(self):
        scan = types.SimpleNamespace(
            pcr=[(index, i * 1_080_000) for i, index in enumerate([0, 1, 2, 102, 202, 302])], first_null=2
        )
        args = types.SimpleNamespace(adjacent_packets=1, adjacent_pct_max=1.0, unpadded_s=None)
        self.assertFalse(timing.check_position(scan, args)[2])
        args.unpadded_s = 4.0
        self.assertTrue(timing.check_position(scan, args)[2])

    def test_padding_that_comes_late_or_never_fails(self):
        self.assertFalse(self.check(unpadded_s=0.07)[2])
        self.assertFalse(self.check(first_null=None, unpadded_s=0.08)[2])


class Rate(unittest.TestCase):
    ARGS = types.SimpleNamespace(
        live=True,
        seconds=120,
        cover_pct=50,
        min_pcr=20,
        release_ms=10,
        release_pct_max=1,
        drift_ms=1000,
        rate_ppm=30,
    )

    def stalled(self, scale):
        """116 s of 25 ms PCRs, one released 737 ms late at 75 s and the next 28 each 23.8 ms
        early, leaving a ~70 ms standing lag: the shape of the 2026-10-11 local failure."""
        lag, pcr = 0.0, []
        for i in range(4648):
            lag += 0.737 if i == 3000 else -0.0238 if 3000 < i <= 3028 else 0.0
            pcr.append((i * 166, round(i * 0.025 * 27_000_000), 1000.0 + i * 0.025 * scale + lag, 256))
        return types.SimpleNamespace(pcr=pcr, new_base=set())

    def test_caught_up_stall_is_bounded_lag_not_rate(self):
        scan = self.stalled(1.0)
        release = timing.check_release(scan, self.ARGS)
        self.assertTrue(release[2], release)
        self.assertLess(abs(release[4]["tail_drift_rate_ms_per_s"]), 0.01)
        rate = timing.check_rate(scan, self.ARGS)
        self.assertTrue(rate[2], rate)
        self.assertEqual(rate[4]["lag_steps"], 1)

    def test_read_delay_wander_is_not_rate(self):
        # Reads only ever land late: up to 4 ms through the start of the graded window, under
        # 0.5 ms either side, on a clock at exactly the media rate.
        rng = random.Random(7)
        scan = types.SimpleNamespace(
            new_base=set(),
            pcr=[
                (
                    i * 166,
                    round(i * 0.025 * 27_000_000),
                    1000.0 + i * 0.025 + rng.uniform(0, 0.004 if 1600 <= i < 2600 else 0.0005),
                    256,
                )
                for i in range(4648)
            ],
        )
        rate = timing.check_rate(scan, self.ARGS)
        self.assertTrue(rate[2], rate)
        self.assertLess(abs(rate[4]["ppm"][0]), 3.0)

    def test_off_rate_clock_fails_through_a_stall(self):
        rate = timing.check_rate(self.stalled(1.001), self.ARGS)
        self.assertFalse(rate[2], rate)
        self.assertAlmostEqual(rate[4]["ppm"][0], -999.0, delta=1.0)


class Evidence(unittest.TestCase):
    def test_live_report_replays_both_clock_rate_verdicts(self):
        for scale in [1.0, 1.001]:
            with self.subTest(scale=scale), tempfile.TemporaryDirectory() as directory:
                scan = timing.Scan()
                scan.pcr = [
                    (i * 266, round(i * 0.04 * 27_000_000), 1000.0 + i * 0.04 * scale, 256) for i in range(3001)
                ]
                # A flagged clock jump must remain excluded when the report is replayed.
                for i in range(1500, len(scan.pcr)):
                    packet, ticks, arrival, pid = scan.pcr[i]
                    scan.pcr[i] = (packet, ticks + 27_000_000, arrival, pid)
                scan.new_base = {1500}
                scan.packets = scan.pcr[-1][0] + 1
                report = pathlib.Path(directory) / "timing.json"
                argv = ["pcr-timing.py", "--live", "--seconds", "120", "--report-json", str(report)]
                with patch.object(sys, "argv", argv), patch.object(timing, "scan_live", return_value=scan):
                    with contextlib.redirect_stdout(io.StringIO()):
                        status = timing.main()
                saved = json.loads(report.read_text())
                replay = types.SimpleNamespace(
                    pcr=saved["pcr_samples"],
                    new_base=set(saved["new_base"]),
                    wraps=saved["wraps"],
                )
                args = types.SimpleNamespace(**saved["parameters"])
                results = {row["name"]: row for row in saved["checks"]}
                for check in [timing.check_rate, timing.check_release, timing.check_value_interval]:
                    name, severity, ok, headline, detail = check(replay, args)
                    self.assertEqual(
                        results[name],
                        dict(
                            name=name,
                            severity=severity,
                            ok=ok,
                            headline=headline,
                            detail=detail,
                        ),
                    )
                self.assertEqual(saved["clock"], "time.monotonic")
                self.assertEqual(saved["new_base"], [1500])
                self.assertEqual(results["pcr-rate"]["ok"], scale == 1.0)
                self.assertTrue(results["pcr-release-timing"]["ok"])
                self.assertEqual(status, 0 if scale == 1.0 else 1)


def packet(ticks=None):
    """A null packet, or one on PID 256 carrying `ticks` as its PCR."""
    if ticks is None:
        return bytes([timing.SYNC, 0x1F, 0xFF, 0x10]) + bytes(timing.PKT - 4)
    base = ticks // 300
    field = [183, 0x10, *(base >> 1).to_bytes(4, "big"), (base & 1) << 7 | 0x7E, ticks % 300]
    return bytes([timing.SYNC, 0x01, 0x00, 0x20, *field]).ljust(timing.PKT, b"\xff")


class Arrivals(unittest.TestCase):
    """100 s of 25 ms slots, a PCR and three nulls each, with when each was released."""

    SLOTS = 4000

    def grade(self, released, seconds=100, slots=SLOTS):
        """main's verdicts on a capture whose slot `i` was released at `released(i)` seconds."""
        slot = 4 * timing.PKT
        with tempfile.TemporaryDirectory() as directory:
            capture, arrivals, report = (pathlib.Path(directory) / name for name in ("a.ts", "a.txt", "a.json"))
            capture.write_bytes(b"".join(packet(i * 675_000) + packet() * 3 for i in range(slots)))
            arrivals.write_text("".join(f"{(i + 1) * slot} {released(i):.9f}\n" for i in range(slots)))
            argv = ["pcr-timing.py", str(capture), "--arrivals", str(arrivals), "--seconds", str(seconds)]
            with patch.object(sys, "argv", [*argv, "--report-json", str(report)]):
                with contextlib.redirect_stdout(io.StringIO()):
                    status = timing.main()
            failed = {row["name"] for row in json.loads(report.read_text())["checks"] if not row["ok"]}
        self.assertEqual(status, 1 if failed else 0)
        return failed

    def test_a_capture_released_on_its_clock_passes(self):
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025), set())

    def test_one_late_or_early_release_fails(self):
        for off in (0.011, -0.011):
            with self.subTest(off=off):
                self.assertEqual(self.grade(lambda i: 2 + i * 0.025 + (off if i == 400 else 0)), {"pcr-release-timing"})

    def test_a_drifting_release_fails(self):
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025 * (1 + 40e-6)), {"pcr-rate"})
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025 * (1 + 20e-6)), set())

    def test_a_small_step_is_not_rate(self):
        # One 0.75 ms step two thirds in, where a line fit over 13 s would read 80 ppm.
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025 + (i >= 2600) * 0.00075), set())
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025 + (i >= 500) * 0.00075, seconds=20, slots=800), set())

    def test_a_burst_fails(self):
        self.assertIn("pcr-release-timing", self.grade(lambda i: 2.0))

    def test_a_capture_far_shorter_than_its_source_fails(self):
        self.assertEqual(self.grade(lambda i: 2 + i * 0.025, seconds=300), {"pcr-release-timing"})

    def test_a_large_run_stays_a_burst(self):
        # Every 200 ms, eight slots at once.
        self.assertIn("pcr-release-timing", self.grade(lambda i: 2 + i // 8 * 0.2))

    def test_arrivals_must_cover_the_capture(self):
        with tempfile.TemporaryDirectory() as directory:
            capture, arrivals = pathlib.Path(directory) / "a.ts", pathlib.Path(directory) / "a.txt"
            capture.write_bytes(packet() * 4)
            for text in (f"{timing.PKT * 3} 1.0\n", f"{timing.PKT * 4} 1.0\n{timing.PKT * 4} 2.0\n"):
                arrivals.write_text(text)
                with self.assertRaises(SystemExit):
                    timing.scan_arrivals(capture, arrivals)


class Live(unittest.TestCase):
    def test_the_window_bounds_a_plain_read(self):
        """scan_live counts what a writer sends before falling silent past the 0.2 s window."""
        now = [0.0]
        batches = [io.BytesIO(packet() * 20), io.BytesIO(packet() * 20)]

        class Writer:
            def read1(self, n):
                data = batches[0].read1(n)
                if batches[0].tell() == len(batches[0].getbuffer()):
                    # The batch is spent: the writer stays silent until past the window.
                    batches.pop(0)
                    now[0] += 0.4
                return data

        stdin = types.SimpleNamespace(buffer=Writer())
        with (
            patch.object(sys, "stdin", stdin),
            patch.object(timing.time, "monotonic", lambda: now[0]),
            patch.object(timing.select, "select", lambda r, w, x, timeout=None: (r, w, x)),
        ):
            self.assertEqual(timing.scan_live(0.2).packets, 20)


if __name__ == "__main__":
    unittest.main()
