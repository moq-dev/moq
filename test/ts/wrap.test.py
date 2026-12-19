import unittest
from importlib import import_module

import tslib
import wrap

fixtures = import_module("tstd-controls")
HZ = 27_000_000


def clip(seconds: int) -> bytes:
    """A PCR and a video PES (PTS and DTS 0.1 s ahead of it) every second."""
    out = []
    for k in range(seconds):
        ticks = (100 + k) * HZ
        out.append(fixtures.packet(0x100, k % 16, adaptation=fixtures.clock(0x10, ticks)))
        stamp = ticks // 300 + 9_000
        pes = b"\0\0\1\xe0\0\0\x80\xc0\x0a" + tslib.timestamp_field(3, stamp + 3_000) + tslib.timestamp_field(1, stamp)
        out.append(fixtures.packet(0x100, k % 16, pes + b"\0" * 16, pusi=True))
    return b"".join(out)


class Wrap(unittest.TestCase):
    def test_the_clock_wraps_at_the_point_asked(self):
        moved = tslib.packets(wrap.shift(clip(20), 10))
        clocks = [t for p in moved if (t := tslib.pcr(p)) is not None]
        self.assertEqual(clocks[0], tslib.PCR_WRAP - 10 * HZ)
        self.assertEqual(clocks[10], 0)
        self.assertTrue(all((b - a) % tslib.PCR_WRAP == HZ for a, b in zip(clocks, clocks[1:])))

    def test_timestamps_keep_their_lead_on_the_clock(self):
        moved = tslib.packets(wrap.shift(clip(20), 10))
        clocks = [t for p in moved if (t := tslib.pcr(p)) is not None]
        times = [t for p in moved if (t := tslib.pes_times(p)) is not None]
        for clock, (pts, dts) in zip(clocks, times):
            self.assertEqual((dts - clock // 300) % tslib.STAMP_WRAP, 9_000)
            self.assertEqual((pts - dts) % tslib.STAMP_WRAP, 3_000)
        self.assertLess(times[12][1], times[8][1])

    def test_a_split_pes_header_is_refused(self):
        # The header's first nine bytes end the packet, so its PTS and DTS fall in the next.
        header = b"\0\0\1\xe0\0\0\x80\xc0\x0a"
        split = clip(1)[:188] + bytes([0x47, 0x41, 0x00, 0x30, 174, 0]) + b"\xff" * 173 + header
        with self.assertRaises(ValueError):
            wrap.shift(split, 0.5)


if __name__ == "__main__":
    unittest.main()
