import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import recovery
import tslib

SECOND = 90_000


def pictures(*stamps, key_every=25):
    """[(index, PTS, keyframe)] at 25 fps from each start stamp, one keyframe a second."""
    return [(i, t % tslib.STAMP_WRAP, i % key_every == 0) for i, t in enumerate(stamps)]


def stamp(pictures, index):
    """PTS of the picture whose first packet is at `index`."""
    return next(pts for i, pts, _ in pictures if i == index)


class Cut(unittest.TestCase):
    def test_the_first_source_keyframe_past_the_cut_anchors_it(self):
        src = pictures(*(1_000 + i * 3_600 for i in range(500)))
        cap = src[100:]
        want, start = recovery.cut(src, cap, src[0][1], 14)
        self.assertEqual(want, 1_000 + 14 * SECOND)
        self.assertEqual(stamp(cap, start), want)

    def test_a_capture_missing_that_keyframe_never_recovered(self):
        src = pictures(*(1_000 + i * 3_600 for i in range(500)))
        # The capture has later keyframes, but not the one at 14 s.
        cap = [p for p in src if p[1] != 1_000 + 14 * SECOND]
        want, start = recovery.cut(src, cap, src[0][1], 14)
        self.assertEqual(want, 1_000 + 14 * SECOND)
        self.assertIsNone(start)

    def test_a_source_ending_before_the_cut_has_no_anchor(self):
        src = pictures(*(i * 3_600 for i in range(300)))
        self.assertEqual(recovery.cut(src, src, 0, 14), (None, None))

    def test_a_tick_of_rounding_across_the_wrap_still_matches(self):
        base = tslib.STAMP_WRAP - 10 * SECOND
        src = pictures(*(base + i * 3_600 for i in range(500)))
        # The export floors to its microsecond timeline: each stamp a tick early, past the wrap.
        cap = [(i, (t - 1) % tslib.STAMP_WRAP, key) for i, t, key in src]
        want, start = recovery.cut(src, cap, base, 14)
        self.assertEqual(want, 4 * SECOND)
        self.assertEqual(stamp(cap, start), 4 * SECOND - 1)


if __name__ == "__main__":
    unittest.main()
