#!/usr/bin/env python3
"""The pop metric, scene-cut exclusion, and grade, on rows built by hand."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import analyze


def row(scores, added=None, source=None, gop=10, bytes_=1000):
    """Records for a row of `scores` with a keyframe every `gop` frames."""
    count = len(scores)
    added = added or [0.0] * count
    source = source or [0.0] * count
    coded = [{"index": i, "bytes": bytes_, "keyframe": i % gop == 0} for i in range(count)]
    changes = [
        {"source_change": None, "added_change": None}
        if i == 0
        else {"source_change": source[i], "added_change": added[i]}
        for i in range(count)
    ]
    return analyze.frames(coded, list(range(count)), scores, changes)


def graded(records):
    return analyze.summary(records, analyze.gops(records))


class Frames(unittest.TestCase):
    def test_a_skipped_frame_is_left_out(self):
        coded = [{"index": i, "bytes": 10, "keyframe": i == 0} for i in (0, 1, 3)]
        changes = [{"source_change": None, "added_change": None}] + [{"source_change": 1.0, "added_change": 0.5}] * 2
        records = analyze.frames(coded, [0, 1, 3], [90.0, 91.0, 92.0], changes)
        self.assertEqual([record["index"] for record in records], [0, 1, 3])

    def test_a_coded_frame_without_a_picture_fails(self):
        coded = [{"index": i, "bytes": 10, "keyframe": i == 0} for i in range(3)]
        changes = [{"source_change": None, "added_change": None}, {"source_change": 1.0, "added_change": 0.5}]
        with self.assertRaises(ValueError):
            analyze.frames(coded, [0, 2], [90.0, 92.0], changes)

    def test_mismatched_lengths_fail(self):
        coded = [{"index": 0, "bytes": 10, "keyframe": True}]
        with self.assertRaises(ValueError):
            analyze.frames(coded, [0], [90.0, 91.0], [{"source_change": None, "added_change": None}])

    def test_a_row_must_open_on_a_keyframe(self):
        coded = [{"index": 0, "bytes": 10, "keyframe": False}]
        with self.assertRaises(ValueError):
            analyze.frames(coded, [0], [90.0], [{"source_change": None, "added_change": None}])


class Pops(unittest.TestCase):
    def test_a_static_clip_grades_against_the_floors(self):
        # Nothing changes between frames, so both medians are zero and each divisor is its floor.
        scores = [95.0] * 30
        added = [0.0] * 30
        added[10] = added[20] = 3.0
        scores[10] = scores[20] = 95.0 + 3 * analyze.VMAF_STEP_FLOOR
        numbers = graded(row(scores, added))
        self.assertAlmostEqual(numbers["vmaf_pop"], 3.0)
        self.assertAlmostEqual(numbers["flicker_pop"], 3.0 / analyze.FLICKER_FLOOR)
        self.assertEqual(numbers["boundaries"], 2)

    def test_a_clean_static_clip_has_no_pop(self):
        numbers = graded(row([97.0] * 30))
        self.assertEqual(numbers["vmaf_pop"], 0.0)
        self.assertEqual(numbers["flicker_pop"], 0.0)

    def test_a_busy_clip_divides_by_its_own_median(self):
        # Non-key frames already flicker by 4 codes, so a 6-code boundary is a ratio of 1.5.
        added = [4.0] * 30
        added[10] = added[20] = 6.0
        numbers = graded(row([90.0] * 30, added))
        self.assertAlmostEqual(numbers["flicker_pop"], 1.5)

    def test_the_step_is_against_the_frames_before(self):
        # Quality sags through each GoP and jumps back at the keyframe: the pop in the plots.
        scores = [95.0 - (i % 10) for i in range(30)]
        records = row(scores)
        steps = analyze.steps(records)
        window = [95.0 - i for i in range(2, 10)]
        self.assertAlmostEqual(steps[10], 95.0 - sum(window) / len(window))
        self.assertGreater(graded(records)["vmaf_pop"], 1.5)

    def test_a_scene_cut_boundary_is_excluded(self):
        source = [1.0] * 30
        source[10] = 80.0
        added = [0.0] * 30
        added[10] = 9.0
        records = row([95.0] * 30, added, source)
        groups = analyze.gops(records)
        self.assertTrue(groups[1]["boundary"]["scene_cut"])
        self.assertFalse(groups[2]["boundary"]["scene_cut"])
        numbers = analyze.summary(records, groups)
        self.assertEqual(numbers["excluded"], 1)
        self.assertEqual(numbers["flicker_pop"], 0.0)

    def test_a_high_motion_clip_needs_more_than_the_absolute_change_to_cut(self):
        # Every frame changes by 25 codes, so 30 is under four times the median.
        source = [25.0] * 30
        source[10] = 30.0
        groups = analyze.gops(row([95.0] * 30, source=source))
        self.assertFalse(groups[1]["boundary"]["scene_cut"])

    def test_gops_report_bytes_and_scores(self):
        groups = analyze.gops(row([90.0 + i % 10 for i in range(20)], bytes_=7))
        self.assertEqual([gop["start"] for gop in groups], [0, 10])
        self.assertIsNone(groups[0]["boundary"])
        self.assertEqual(groups[1]["bytes"], 70)
        self.assertEqual(groups[1]["vmaf_min"], 90.0)
        self.assertAlmostEqual(groups[1]["vmaf_mean"], 94.5)


class OnDemand(unittest.TestCase):
    def test_a_fetched_run_splits_where_live_took_over(self):
        records = row([90.0] * 40)
        fetched, splice = analyze.split(records, 30)
        self.assertEqual([record["index"] for record in fetched], list(range(30)))
        # The last fetched GoP leads in, so the splice has one boundary to grade.
        self.assertEqual([record["index"] for record in splice], list(range(20, 40)))
        self.assertEqual(graded(splice)["boundaries"], 1)

    def test_a_live_frame_the_encoder_skipped_still_splits_at_its_group(self):
        records = [record for record in row([90.0] * 40) if record["index"] != 30]
        next(record for record in records if record["index"] == 31)["type"] = "I"
        fetched, splice = analyze.split(records, 30)
        self.assertEqual(fetched[-1]["index"], 29)
        self.assertEqual(splice[0]["index"], 20)

    def test_a_run_without_both_sides_fails(self):
        for live in (0, 40):
            with self.assertRaises(ValueError):
                analyze.split(row([90.0] * 40), live)

    def test_a_cold_first_group_shows_against_the_steady_row(self):
        # No boundary precedes it, so the pop ratio cannot see it.
        steady = row([90.0] * 20)
        cold = row([84.0] * 10 + [91.0] * 10)
        groups = analyze.gops(cold)
        self.assertEqual(analyze.cold(groups, cold, steady), {"vmaf_drop": 6.0, "vmaf_dip": 6.0})
        self.assertAlmostEqual(groups[1]["drop"], -1.0)

    def test_a_few_starved_frames_after_a_keyframe_show_as_a_dip(self):
        # The keyframe is as good as the steady one's, and the GoP's mean hides the rest.
        steady = row([90.0] * 40, gop=20)
        cold = row([90.0] * 21 + [72.0] + [90.0] * 18, gop=20)
        groups = analyze.gops(cold)
        self.assertEqual(groups[1]["boundary"]["vmaf_pop"], 0.0)
        falls = analyze.cold(groups, cold, steady)
        self.assertAlmostEqual(falls["vmaf_drop"], 0.9)
        self.assertAlmostEqual(falls["vmaf_dip"], 18.0)

    def test_only_a_first_frame_the_steady_row_shares_counts(self):
        # VMAF scores a run's first frame low for want of motion, whichever run it is.
        steady = row([80.0] + [90.0] * 39)
        self.assertAlmostEqual(analyze.cold(analyze.gops(steady), steady, steady)["vmaf_dip"], 0.0)
        late = row([80.0] + [90.0] * 19)
        for record in late:
            record["index"] += 10
        self.assertAlmostEqual(analyze.cold(analyze.gops(late), late, steady)["vmaf_dip"], 0.0)
        opened = row([70.0] + [90.0] * 19)
        self.assertAlmostEqual(analyze.cold(analyze.gops(opened), opened, steady)["vmaf_dip"], 10.0)

    def test_a_splices_first_keyframe_counts(self):
        # It opens the row but not the run, so VMAF scored it with the pictures before it.
        steady = row([80.0] + [90.0] * 39)
        run = row([80.0] + [90.0] * 9 + [70.0] + [90.0] * 29)
        _, splice = analyze.split(run, 20)
        self.assertEqual(splice[0]["index"], 10)
        falls = analyze.cold(analyze.gops(splice), splice, steady)
        self.assertAlmostEqual(falls["vmaf_dip"], 20.0)
        self.assertAlmostEqual(falls["vmaf_drop"], 2.0)

    def test_a_fall_compares_only_frames_both_rows_show(self):
        steady = [record for record in row([90.0 + i for i in range(10)]) if record["index"] != 9]
        records = [record for record in row([90.0 + i for i in range(10)]) if record["index"] != 5]
        self.assertEqual(analyze.cold(analyze.gops(records), records, steady), {"vmaf_drop": 0.0, "vmaf_dip": 0.0})

    def test_a_group_the_steady_row_never_shows_fails(self):
        records = row([90.0] * 20)
        with self.assertRaises(ValueError):
            analyze.cold(analyze.gops(records), records, records[:10])


class Bitrate(unittest.TestCase):
    def test_a_partial_row_is_measured_over_its_own_frames(self):
        # 1000 bytes a frame at 10 frames a second is 80 kbit/s, however much of the run a row holds.
        run = row([90.0] * 40)
        fetched, splice = analyze.split(run, 20)
        self.assertAlmostEqual(analyze.kbps(run, 40, 10), 80.0)
        self.assertAlmostEqual(analyze.kbps(fetched, 20, 10), 80.0)
        self.assertAlmostEqual(analyze.kbps(splice, 40, 10), 80.0)

    def test_skipped_frames_take_their_time(self):
        # Half of each GoP is skipped, its last frames included.
        run = [record for record in row([90.0] * 40) if record["index"] % 10 < 5]
        fetched, splice = analyze.split(run, 20)
        self.assertAlmostEqual(analyze.kbps(fetched, 20, 10), 40.0)
        self.assertAlmostEqual(analyze.kbps(splice, 40, 10), 40.0)


BUDGET = {
    "floor": {"vmaf_mean": 90.0, "vmaf_min": 80.0},
    "ceiling": {"vmaf_pop": 2.0, "flicker_pop": 1.5},
}


class Grade(unittest.TestCase):
    numbers = {"vmaf_mean": 92.0, "vmaf_min": 85.0, "vmaf_pop": 1.0, "flicker_pop": 1.0}

    def test_within_budget(self):
        self.assertEqual(analyze.grade(self.numbers, BUDGET), [])

    def test_each_breach_is_named(self):
        breaches = analyze.grade({**self.numbers, "vmaf_min": 79.0, "flicker_pop": 2.0}, BUDGET)
        self.assertEqual(len(breaches), 2)
        self.assertIn("vmaf_min", breaches[0])
        self.assertIn("flicker_pop", breaches[1])

    def test_a_row_without_a_budget_fails(self):
        self.assertEqual(analyze.grade(self.numbers, None), ["no budget for this row"])

    def test_a_missing_key_fails(self):
        budget = {"floor": {"vmaf_mean": 90.0}, "ceiling": BUDGET["ceiling"]}
        self.assertEqual(analyze.grade(self.numbers, budget), ["no vmaf_min floor"])

    def test_an_on_demand_row_is_held_to_its_falls(self):
        numbers = {**self.numbers, "vmaf_drop": 1.2, "vmaf_dip": 5.0}
        self.assertEqual(analyze.grade(numbers, BUDGET), ["no vmaf_drop ceiling", "no vmaf_dip ceiling"])
        budget = {**BUDGET, "ceiling": {**BUDGET["ceiling"], "vmaf_drop": 1.3, "vmaf_dip": 4.0}}
        self.assertEqual(analyze.grade(numbers, budget), ["vmaf_dip 5.00 > ceiling 4.0"])
        self.assertEqual(analyze.grade(self.numbers, budget), [])

    def test_an_injected_step_is_caught_on_a_static_clip(self):
        # The negative control end to end: a clean static row, then the same row with
        # every other GoP brightened by four codes.
        clean = graded(row([95.0] * 30))
        added = [0.0] * 30
        added[10] = added[20] = 4.0
        stepped = graded(row([95.0] * 30, added))
        budget = {
            "floor": BUDGET["floor"],
            "ceiling": {"vmaf_pop": clean["vmaf_pop"] * 1.1 + 0.1, "flicker_pop": clean["flicker_pop"] * 1.1 + 0.1},
        }
        self.assertTrue(analyze.caught(stepped, budget))
        self.assertFalse(analyze.caught(clean, budget))


class Budget(unittest.TestCase):
    def test_the_worst_night_sets_each_bound(self):
        nights = [
            {"vmaf_mean": 92.04, "vmaf_min": 85.0, "vmaf_pop": 1.0, "flicker_pop": 0.0},
            {"vmaf_mean": 91.96, "vmaf_min": 86.0, "vmaf_pop": 2.0, "flicker_pop": 0.5},
        ]
        self.assertEqual(
            analyze.budget(nights),
            {
                "floor": {"vmaf_mean": 91.4, "vmaf_min": 84.0},
                "ceiling": {"vmaf_pop": 2.3, "flicker_pop": 0.7},
            },
        )

    def test_every_night_passes_its_own_budget(self):
        nights = [
            {"vmaf_mean": 80.0 + i / 7, "vmaf_min": 70.0, "vmaf_pop": i / 3, "flicker_pop": 1.0, "vmaf_drop": i / 9}
            for i in range(7)
        ]
        bounds = analyze.budget(nights)
        for night in nights:
            self.assertEqual(analyze.grade(night, bounds), [])


if __name__ == "__main__":
    unittest.main()
