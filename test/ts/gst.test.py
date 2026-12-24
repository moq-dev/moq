import subprocess
import tempfile
import unittest
from pathlib import Path

import gst
import tslib


def clip(path: Path) -> bytes:
    """Four seconds of closed-GOP H.264 and AAC, a PES per frame."""
    subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25"]
        + ["-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=48000", "-t", "4"]
        + [
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-x264-params",
            "keyint=25:min-keyint=25:scenecut=0",
        ]
        + ["-c:a", "aac", "-f", "mpegts", "-pes_payload_size", "0", str(path)],
        check=True,
    )
    return path.read_bytes()


def edit(data: bytes, keep) -> bytes:
    """The packets `keep(index, packet)` returns, None dropping one."""
    out = [keep(i, p) for i, p in enumerate(tslib.packets(data))]
    return b"".join(p for p in out if p is not None)


class Media(unittest.TestCase):
    def test_caps_features_are_not_part_of_the_media_type(self):
        fields = ", format=(string)NV12, width=(int)320, height=(int)240, framerate=(fraction)25/1"
        plain = gst.Stream("s0", "video/x-raw" + fields).media()
        self.assertEqual(plain, ("video/x-raw", {"width": "320", "height": "240", "framerate": "25/1"}))
        for features in ("(memory:GLMemory)", "(memory:GLMemory, meta:GstVideoOverlayComposition)"):
            with self.subTest(features):
                self.assertEqual(gst.Stream("s0", "video/x-raw" + features + fields).media(), plain)


class Gst(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.root = Path(cls.tmp.name)
        cls.source = cls.root / "source.ts"
        cls.data = clip(cls.source)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def grade(self, data: bytes) -> dict:
        capture = self.root / "capture.ts"
        capture.write_bytes(data)
        return gst.grade(str(self.source), str(capture))

    def failure(self, data: bytes) -> str:
        with self.assertRaises(gst.Failure) as caught:
            self.grade(data)
        return caught.exception.check

    def test_the_source_passes(self):
        report = self.grade(self.data)
        self.assertEqual(report["streams"]["video/x-h264"]["units"], 100)
        # openh264 and faad decode it, a picture for each coded one.
        self.assertEqual(report["decoded"]["video/x-raw"], 100)
        self.assertGreater(report["decoded"]["audio/x-raw"], 0)

    def test_a_late_join_passes(self):
        # From the second GOP's keyframe, the first PES on the video PID past two seconds' worth of packets.
        packets = tslib.packets(self.data)
        at = next(
            i
            for i, p in enumerate(packets)
            if i > len(packets) // 3 and tslib.pid(p) == 0x100 and tslib.pusi(p) and tslib.adaptation(p)[:1] == b"\x50"
        )
        tables = b"".join(p for p in packets[:at] if tslib.pid(p) in (0, 0x1000))
        report = self.grade(tables + b"".join(packets[at:]))
        self.assertLess(report["streams"]["video/x-h264"]["units"], 100)

    def test_a_missing_picture_fails(self):
        starts = [i for i, p in enumerate(tslib.packets(self.data)) if tslib.pid(p) == 0x100 and tslib.pusi(p)]
        lost = [i for i in range(starts[60], starts[61]) if tslib.pid(tslib.packets(self.data)[i]) == 0x100]

        def drop(i, p):
            # The video's continuity counters carry on past the gap, so nothing but the units says so.
            if i in lost:
                return None
            if i > lost[-1] and tslib.pid(p) == 0x100:
                return p[:3] + bytes([p[3] & 0xF0 | (p[3] - len(lost)) & 0x0F]) + p[4:]
            return p

        self.assertEqual(self.failure(edit(self.data, drop)), "units")

    def test_audio_moved_against_the_video_fails(self):
        def later(_, p):
            times = tslib.pes_times(p) if tslib.pid(p) == 0x101 else None
            if not times:
                return p
            at = tslib.payload_offset(p) + 9
            return p[:at] + tslib.timestamp_field(2, times[0] + 900) + p[at + 5 :]

        self.assertEqual(self.failure(edit(self.data, later)), "sync")


if __name__ == "__main__":
    unittest.main()
