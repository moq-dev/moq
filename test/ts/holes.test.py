import contextlib
import importlib.util
import io
import pathlib
import subprocess
import sys
import tempfile
import unittest
from fractions import Fraction
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("holes", pathlib.Path(__file__).with_name("holes.py"))
holes = importlib.util.module_from_spec(spec)
spec.loader.exec_module(holes)


class Holes(unittest.TestCase):
    SOURCE = [i * 2160 for i in range(50)]

    def test_continuous(self):
        self.assertEqual(holes.step(self.SOURCE), 2160)
        self.assertEqual(holes.holes(self.SOURCE, 2160), [])

    def test_one_lost_frame(self):
        dts = [i * 2160 for i in range(50) if i != 20]
        self.assertEqual(holes.holes(dts, holes.step(self.SOURCE)), [(19 * 2160, 2 * 2160)])

    def test_every_other_frame_lost(self):
        # The capture's own step is two frames and its last frame is the source's, so only
        # the source's step shows that half the media is gone.
        dts = self.SOURCE[1::2]
        self.assertEqual(len(holes.holes(dts, holes.step(self.SOURCE))), len(dts) - 1)

    def test_jitter_within_half_a_frame(self):
        # 90 kHz rounding of a 1024-sample frame at 44.1 kHz alternates 2089 and 2090.
        dts = [i * 2089 + i // 2 for i in range(50)]
        self.assertEqual(holes.holes(dts, holes.step(dts)), [])

    def test_too_short(self):
        self.assertEqual(holes.step([0]), 0)


# Two B-pyramid groups of 25 frames in decode order (I P B b b ...), in 40 ms frames.
PYRAMID = [0] + [i + d for i in range(1, 25, 4) for d in (3, 1, 0, 2)]


class PerGroupDecodeTimes(unittest.TestCase):
    PTS = [(g * 25 + i) * 3600 for g in range(2) for i in PYRAMID]
    # The export decodes each group's first two frames a frame period apart below its earliest
    # presentation, but the first group's two frames apart: the least spacing of its first three
    # frames, with no group before it to show the cadence. So its decode timestamps step with
    # nothing lost, the first group's leading frames decoding before the timeline's zero.
    DTS = [(i - 2) * 2 * 3600 for i in range(2)] + [i * 3600 for i in range(48)]

    def test_decode_steps_at_groups_are_not_holes(self):
        self.assertTrue(holes.holes(self.DTS, 3600))
        self.assertEqual(holes.holes(sorted(self.PTS), holes.step(sorted(self.PTS))), [])

    def test_a_lost_b_picture_is_a_hole(self):
        lost = self.PTS[:10] + self.PTS[11:]
        self.assertEqual(len(holes.holes(sorted(lost), holes.step(sorted(self.PTS)))), 1)

    def grade(self, kept: list[int]) -> int:
        def stream(index):
            dts, pts = [self.DTS[i] for i in index], [self.PTS[i] for i in index]
            return holes.Stream(
                {"codec_name": "h264", "time_base": "1/90000"},
                dts,
                pts,
                [True] * len(pts),
                tuple(Fraction(t, 90_000) for t in (min(pts), max(pts), dts[-1])),
            )

        with (
            patch.object(holes, "probe", side_effect=[{"0x101": stream(kept)}, {"0x101": stream(range(50))}]),
            patch.object(sys, "argv", ["holes.py", "capture.ts", "source.ts"]),
            contextlib.redirect_stdout(io.StringIO()),
            self.assertRaises(SystemExit) as exit,
        ):
            holes.main()
        return exit.exception.code

    def test_main_grades_presentation_timestamps(self):
        self.assertEqual(self.grade(range(50)), 0)
        self.assertEqual(self.grade([i for i in range(50) if i != 10]), 1)


class Shed(unittest.TestCase):
    # Four groups of 25 frames, each opening on a sync frame, with each P picture decoded ahead
    # of the B picture it presents after.
    PTS = [(i + (0 if i % 25 == 0 else 1 if i % 25 % 2 else -1)) * 3600 for i in range(100)]
    SYNC = [i % 25 == 0 for i in range(100)]

    def grade(self, *lost: range) -> holes.Shed:
        kept = [t for i, t in enumerate(self.PTS) if not any(i in r for r in lost)]
        return holes.shed(self.PTS, self.SYNC, kept)

    def test_whole(self):
        self.assertEqual(self.grade(), holes.Shed(missing=0, mid_group=[], tail=0, unmatched=[]))

    def test_whole_group(self):
        self.assertEqual(self.grade(range(25, 50)), holes.Shed(missing=25, mid_group=[], tail=0, unmatched=[]))

    def test_rest_of_a_group(self):
        # The rest of a group skipped once it went stale, resuming at the next one.
        self.assertEqual(self.grade(range(40, 50)), holes.Shed(missing=10, mid_group=[], tail=0, unmatched=[]))

    def test_late_join(self):
        # Groups before the first kept frame are the join, not shed.
        self.assertEqual(self.grade(range(0, 50)), holes.Shed(missing=0, mid_group=[], tail=0, unmatched=[]))

    def test_reordered(self):
        kept = list(self.PTS)
        kept[30], kept[31] = kept[31], kept[30]
        self.assertTrue(holes.shed(self.PTS, self.SYNC, kept).unmatched)

    def test_repeated(self):
        kept = self.PTS[:31] + self.PTS[30:]
        self.assertTrue(holes.shed(self.PTS, self.SYNC, kept).unmatched)

    def test_not_in_the_source(self):
        self.assertTrue(holes.shed(self.PTS, self.SYNC, self.PTS + [1000 * 3600]).unmatched)

    def test_resumes_mid_group(self):
        graded = self.grade(range(40, 45))
        self.assertEqual(graded.mid_group, self.PTS[45:50])

    def test_joins_mid_group(self):
        # Opening on a frame whose group's sync frame was never captured is as undecodable as resuming there.
        self.assertEqual(self.grade(range(0, 30)).mid_group, self.PTS[30:50])

    def test_lost_tail(self):
        # Shedding the last group means the export fell behind and never caught up.
        self.assertEqual(self.grade(range(90, 100)).tail, 10)
        self.assertEqual(self.grade(range(75, 100)).tail, 25)


class Cuts(unittest.TestCase):
    # First PTS, last PTS, last DTS: the last pictures in decode order are B pictures presented before the P.
    SOURCE = (Fraction(1), Fraction(31), Fraction(30) + Fraction(23, 25))
    FRAME = Fraction(1, 25)

    def test_joined_on_a_later_group(self):
        capture = (Fraction(3), *self.SOURCE[1:])
        self.assertEqual(holes.cuts(self.SOURCE, capture, self.FRAME), [])

    def test_lost_tail(self):
        # One continuous stream that stops early has no hole and nothing to compare against.
        capture = (Fraction(3), Fraction(27), Fraction(26))
        self.assertEqual(len(holes.cuts(self.SOURCE, capture, self.FRAME)), 1)

    def test_lost_trailing_b_pictures(self):
        # The last P picture still presents last, and nothing after it leaves a step.
        capture = (Fraction(3), Fraction(31), Fraction(30) + Fraction(20, 25))
        self.assertEqual(len(holes.cuts(self.SOURCE, capture, self.FRAME)), 1)


class LatestStarts(unittest.TestCase):
    # The congested path's clip: 25 fps video in 1 s groups from 1.48 s, and MP2 audio of 24 ms
    # frames from 1.47 s, a frame's fraction ahead of it.
    VIDEO = [133_200 + i * 3600 for i in range(500)]
    AUDIO = [132_300 + i * 2160 for i in range(800)]

    @staticmethod
    def stream(kind: str, pts: list[int]) -> holes.Stream:
        return holes.Stream(
            {"codec_type": kind, "time_base": "1/90000"},
            pts,
            pts,
            [True] * len(pts),
            tuple(Fraction(t, 90_000) for t in (pts[0], pts[-1], pts[-1])),
        )

    def late(self, video: Fraction, audio: Fraction) -> dict[str, list[str]]:
        """The reasons for a capture whose video starts at `video` seconds and audio at `audio`."""
        source = {"0x100": self.stream("video", self.VIDEO), "0x101": self.stream("audio", self.AUDIO)}
        capture = {"0x100": (video, Fraction(0), Fraction(0)), "0x101": (audio, Fraction(0), Fraction(0))}
        latest = holes.latest_starts(source, {pid: span[0] for pid, span in capture.items()}, holes.JOIN)
        found = {pid: holes.late(source[pid].span, capture[pid], latest[pid]) for pid in source}
        return {pid: reasons for pid, reasons in found.items() if reasons}

    def test_audio_joins_with_the_video(self):
        # Joined on the keyframe at 4.48 s, 3 s past the video's start: the audio's first frame
        # from there is at 4.494 s, 3.024 s past its own.
        self.assertEqual(self.late(Fraction(448, 100), Fraction(4494, 1000)), {})

    def test_a_join_past_its_group_fails(self):
        self.assertEqual(set(self.late(Fraction(552, 100), Fraction(5502, 1000))), {"0x100", "0x101"})

    def test_audio_a_second_after_the_video_fails(self):
        # Video joined at 3.48 s, so audio from 4.494 s would leave a second of video without it.
        self.assertEqual(set(self.late(Fraction(348, 100), Fraction(4494, 1000))), {"0x101"})

    def test_audio_a_frame_after_the_video_join_fails(self):
        self.assertEqual(set(self.late(Fraction(448, 100), Fraction(4518, 1000))), {"0x101"})

    def test_audio_the_source_starts_late_counts_from_its_own_start(self):
        source = {
            "0x100": self.stream("video", self.VIDEO),
            "0x101": self.stream("audio", [t + 3 * 90_000 for t in self.AUDIO]),
        }
        latest = holes.latest_starts(source, {"0x100": Fraction(448, 100)}, holes.JOIN)
        self.assertEqual(latest["0x101"], Fraction(132_300 + 3 * 90_000, 90_000) + holes.JOIN)


class LegacyTimestamps(unittest.TestCase):
    def grade(self, codec, source, capture):
        def stream(pts):
            return holes.Stream(
                {"codec_name": codec, "time_base": "1/90000"},
                pts,
                pts,
                [True] * len(pts),
                tuple(Fraction(t, 90_000) for t in (pts[0], pts[-1], pts[-1])),
            )

        with (
            patch.object(holes, "probe", side_effect=[{"0x101": stream(capture)}, {"0x101": stream(source)}]),
            patch.object(sys, "argv", ["holes.py", "capture.ts", "source.ts", "--shed"]),
            contextlib.redirect_stdout(io.StringIO()),
            self.assertRaises(SystemExit) as exit,
        ):
            holes.main()
        return exit.exception.code

    def test_legacy_microseconds_keep_the_source_frames(self):
        # Legacy audio keeps its cadence, but its microsecond timestamps return
        # one 90 kHz tick early unless they already land on the microsecond grid.
        for codec, first, step, shift in [
            ("mp2", 132298, 2160, 1),
            ("ac3", 132720, 2880, 1),
            ("mp2", 132300, 2160, 0),
            ("ac3", 132723, 2880, 0),
        ]:
            with self.subTest(codec=codec, first=first):
                source = [first + i * step for i in range(5)]
                self.assertEqual(self.grade(codec, source, [t - shift for t in source]), 0)

    def test_aac_may_land_one_tick_early(self):
        source = [1922640 + i * 1920 for i in range(5)]
        self.assertEqual(self.grade("aac", source, [t - i % 2 for i, t in enumerate(source)]), 0)
        self.assertEqual(self.grade("aac", source, [t - 2 for t in source]), 1)
        self.assertEqual(self.grade("aac", source, [t + 1 for t in source]), 1)

    def test_a_shift_beyond_legacy_quantization_fails(self):
        source = [132298 + i * 2160 for i in range(5)]
        self.assertEqual(self.grade("mp2", source, [t - 2 for t in source]), 1)

    def test_a_lost_legacy_tail_still_fails(self):
        source = [132298 + i * 2160 for i in range(5)]
        self.assertEqual(self.grade("mp2", source, [t - 1 for t in source[:-1]]), 1)

    def test_raw_video_does_not_use_legacy_quantization(self):
        source = [133200 + i * 3600 for i in range(5)]
        self.assertEqual(self.grade("h264", source, [t - 1 for t in source]), 1)


class Tables(unittest.TestCase):
    SOURCE = {1: holes.Program(0x1000, 0x100, ["0x100", "0x101"]), 2: holes.Program(0x1001, 0x102, ["0x102", "0x103"])}

    def test_one_program_as_the_source_carries_it(self):
        # The export may write its own PMT PID: the PAT entry is what names it.
        capture = {2: holes.Program(0x1000, 0x102, ["0x102", "0x103"])}
        self.assertEqual(holes.tables(capture, self.SOURCE, 2), [])

    def test_the_other_program_too(self):
        self.assertEqual(len(holes.tables(self.SOURCE, self.SOURCE, 2)), 1)

    def test_another_program(self):
        self.assertEqual(len(holes.tables({1: self.SOURCE[1]}, self.SOURCE, 2)), 1)

    def test_another_pcr_pid(self):
        capture = {2: holes.Program(0x1001, 0x103, ["0x102", "0x103"])}
        self.assertEqual(len(holes.tables(capture, self.SOURCE, 2)), 1)

    def test_a_lost_stream(self):
        capture = {2: holes.Program(0x1001, 0x102, ["0x102"])}
        self.assertEqual(len(holes.tables(capture, self.SOURCE, 2)), 1)


class Join(unittest.TestCase):
    def grade(self, first: int, *flags: str) -> int:
        def stream(pts):
            return holes.Stream(
                {"codec_name": "h264", "codec_type": "video", "time_base": "1/90000"},
                pts,
                pts,
                [True] * len(pts),
                tuple(Fraction(t, 90_000) for t in (pts[0], pts[-1], pts[-1])),
            )

        source = [i * 3600 for i in range(500)]
        with (
            patch.object(holes, "probe", side_effect=[{"0x102": stream(source[first:])}, {"0x102": stream(source)}]),
            patch.object(holes, "programs", return_value={2: holes.Program(0x1001, 0x102, ["0x102"])}),
            patch.object(sys, "argv", ["holes.py", "capture.ts", "source.ts", *flags]),
            contextlib.redirect_stdout(io.StringIO()),
            self.assertRaises(SystemExit) as exit,
        ):
            holes.main()
        return exit.exception.code

    def test_a_late_export_starts_by_its_join(self):
        # 10 s in, at 25 frames a second.
        self.assertEqual(self.grade(250, "--program", "2", "--join", "0"), 1)
        self.assertEqual(self.grade(250, "--program", "2", "--join", "8"), 0)
        self.assertEqual(self.grade(250, "--program", "2", "--join", "6"), 1)

    def test_a_late_export_replaying_from_the_start_fails(self):
        self.assertEqual(self.grade(0, "--program", "2", "--join", "8"), 1)

    def test_a_start_is_graded_only_against_a_join(self):
        # When a real subscriber joined is up to its host.
        self.assertEqual(self.grade(250), 0)
        self.assertEqual(self.grade(250, "--join", "0"), 1)


class Starts(unittest.TestCase):
    # Program 2's shape: 25 fps video in 1.6 s groups, and 48 kHz audio of 1,920-tick frames.
    VIDEO = [i * 3600 for i in range(500)]
    AUDIO = [i * 1920 for i in range(940)]

    @staticmethod
    def stream(kind: str, pts: list[int], sync: list[bool]) -> holes.Stream:
        return holes.Stream(
            {"codec_type": kind, "time_base": "1/90000"},
            pts,
            pts,
            sync,
            tuple(Fraction(t, 90_000) for t in (pts[0], pts[-1], pts[-1])),
        )

    def grade(self, video: int, audio: int, join: int, late: int = 0) -> dict[str, list[str]]:
        """The reasons for a capture whose video starts at frame `video` and audio at `audio`, the
        source's audio starting `late` seconds after its video."""
        keys = [i % 40 == 0 for i in range(len(self.VIDEO))]
        sound = [t + late * 90_000 for t in self.AUDIO]
        source = {
            "0x102": self.stream("video", self.VIDEO, keys),
            "0x103": self.stream("audio", sound, [True] * len(sound)),
        }
        capture = {
            "0x102": self.stream("video", self.VIDEO[video:], keys[video:]),
            "0x103": self.stream("audio", sound[audio:], [True] * (len(sound) - audio)),
        }
        return {pid: reasons for pid, reasons in holes.starts(source, capture, Fraction(join)).items() if reasons}

    def test_a_join_starts_on_the_group_before_it(self):
        # Video from its keyframe at 6.4 s, audio from 6.83 s, joined 8 s in.
        self.assertEqual(self.grade(160, 320, 8), {})
        # A group earlier, on the keyframe at 4.8 s, for a publisher that started late.
        self.assertEqual(self.grade(120, 240, 8), {})

    def test_a_replay_from_before_the_join_fails(self):
        # Both from the start, with no group before 8 s reaching that far back.
        self.assertEqual(set(self.grade(0, 0, 8)), {"0x102", "0x103"})
        # One group further back than allowed, on the keyframe at 3.2 s.
        self.assertEqual(set(self.grade(80, 160, 8)), {"0x102", "0x103"})

    def test_a_join_counts_from_the_program_start_when_audio_starts_late(self):
        # The source's audio from 3 s; the capture's from 6.84 s, beside video from 6.4 s.
        self.assertEqual(self.grade(160, 180, 8, late=3), {})
        # Both from the start of the source is still a replay.
        self.assertEqual(set(self.grade(0, 0, 8, late=3)), {"0x102", "0x103"})

    def test_a_stream_the_source_starts_late_may_start_as_late(self):
        # The source's audio from 3 s, past the first group: the whole capture keeps that delay.
        self.assertEqual(self.grade(0, 0, 0, late=3), {})
        # Audio from 5.13 s, after both the first group and the source's own start, is missing.
        self.assertEqual(set(self.grade(0, 100, 0, late=3)), {"0x103"})

    def test_audio_missing_after_the_first_keyframe_fails(self):
        # Video from 6.4 s, audio only from 8.53 s: over a group late, though inside the join.
        self.assertEqual(set(self.grade(160, 400, 8)), {"0x103"})


class Probe(unittest.TestCase):
    def test_audio_starting_past_the_default_probe(self):
        # Intra-only video ahead of an MP2 stream that starts 3 s in, past FFmpeg's default 5 MB
        # probe: probed that far only, its first PES reads as a hole.
        with tempfile.TemporaryDirectory() as tmp:
            path = str(pathlib.Path(tmp, "late.ts"))
            subprocess.run(
                [
                    "ffmpeg",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=25:duration=4",
                    "-itsoffset",
                    "3",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=sample_rate=48000:duration=1",
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-c:v",
                    "mpeg2video",
                    "-g",
                    "1",
                    "-q:v",
                    "1",
                    "-c:a",
                    "mp2",
                    "-f",
                    "mpegts",
                    path,
                ],
                check=True,
            )
            streams = holes.probe(path)
        dts = streams["0x101"].dts
        self.assertEqual(holes.holes(dts, holes.step(dts)), [])


if __name__ == "__main__":
    unittest.main()
