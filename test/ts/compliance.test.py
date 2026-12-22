import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import compliance
import tslib

PMT_PID = 0x1000


def eac3(stream: int) -> bytes:
    """A six-block 48 kHz E-AC-3 sync frame of 512 bytes; `stream` is byte 2's top bits."""
    return bytes([0x0B, 0x77, stream, 0xFF, 0x3F, 0x80]) + b"\xaa" * 506


class Eac3Frames(unittest.TestCase):
    def test_only_independent_substream_zero_advances_time(self):
        # Independent substream 0, a dependent substream, then independent substream 1.
        for stream, duration in ((0x00, 0.032), (0x40, 0.0), (0x08, 0.0)):
            with self.subTest(stream=stream):
                self.assertEqual(compliance.ac3_frame(eac3(stream), 0), (512, duration))

    def test_unsupported_bsid_is_refused(self):
        for bsid in (9, 10, 17):
            with self.subTest(bsid=bsid):
                frame = bytearray(eac3(0x00))
                frame[5] = bsid << 3
                with self.assertRaises(compliance.Refused):
                    compliance.ac3_frame(bytes(frame), 0)

    def test_reserved_stream_type_is_refused(self):
        with self.assertRaises(compliance.Refused):
            compliance.ac3_frame(eac3(0xC0), 0)

    def test_reserved_reduced_rate_is_refused(self):
        frame = bytearray(eac3(0x00))
        frame[4] = 0xF0  # fscod 3 with fscod2 3
        with self.assertRaises(compliance.Refused):
            compliance.ac3_frame(bytes(frame), 0)


def psi(pid: int, counter: int, table: bytes) -> bytes:
    return bytes([0x47, 0x40 | pid >> 8, pid & 0xFF, 0x10 | counter & 15, 0]) + table + b"\xff" * (183 - len(table))


def tables(*pmts: tuple[int, list[int]]) -> bytes:
    """A PAT, then each PMT as (version, the PIDs of its AAC streams), on PMT_PID."""
    pat = tslib.long_section(0x00, 1, bytes([0, 1, 0xE0 | PMT_PID >> 8, PMT_PID & 0xFF]))
    out = [psi(0, 0, pat)]
    for counter, (version, pids) in enumerate(pmts):
        streams = b"".join(bytes([0x0F, 0xE0 | pid >> 8, pid & 0xFF, 0xF0, 0]) for pid in pids)
        out.append(
            psi(PMT_PID, counter, tslib.long_section(0x02, 1, bytes([0xE1, 0x01, 0xF0, 0]) + streams, version=version))
        )
    return b"".join(out)


def h262(indication: int, rate: int, vbv: int, vbv_delay: int) -> bytes:
    """A sequence header, sequence extension and picture header: profile_and_level_indication,
    bit_rate in bit/s, vbv_buffer_size in 16 kbit units, and the picture's vbv_delay."""
    value = rate // 400
    head = b"\x00\x00\x01\xb3\x2d\x02\x40\x23"
    head += ((value & 0x3FFFF) << 14 | 1 << 13 | (vbv & 0x3FF) << 3).to_bytes(4, "big")
    ext = b"\x00\x00\x01\xb5"
    ext += (1 << 44 | indication << 36 | 1 << 35 | 1 << 33 | (value >> 18) << 17 | 1 << 16 | (vbv >> 10) << 8).to_bytes(
        6, "big"
    )
    picture = b"\x00\x00\x01\x00" + (1 << 19 | vbv_delay << 3).to_bytes(4, "big")
    return head + ext + picture


class Mpeg2Params(unittest.TestCase):
    def test_rbx_follows_the_level(self):
        # Main Profile at Main Level leaks at Rmax; at High Level, at 1.05 times the stream's rate.
        for indication, rbx in ((0x48, 15_000_000), (0x44, 21_000_000)):
            with self.subTest(indication=indication):
                params = compliance.mpeg2_params(h262(indication, 20_000_000, 112, 0xFFFF), set())
                self.assertAlmostEqual(params.rbx, rbx)

    def test_zero_vbv_buffer_is_refused(self):
        with self.assertRaises(compliance.Refused):
            compliance.mpeg2_params(h262(0x48, 4_000_000, 0, 0xFFFF), set())

    def test_vbv_delay_method_is_refused(self):
        es = h262(0x48, 4_000_000, 112, 0x1000)
        compliance.mpeg2_params(es, set())
        compliance.mpeg2_params(h262(0x48, 4_000_000, 112, 0xFFFF), {"leak_invalid"})
        with self.assertRaises(compliance.Refused):
            compliance.mpeg2_params(es, {"leak_invalid"})


class PmtVersions(unittest.TestCase):
    def check(self, *pmts: tuple[int, list[int]]) -> compliance.Check:
        with tempfile.NamedTemporaryFile(suffix=".ts") as handle:
            handle.write(tables(*pmts))
            handle.flush()
            return compliance.check_pmt_versions(handle.name, 188)

    def test_repeats_and_revisions_pass(self):
        check = self.check((0, [0x101]), (0, [0x101]), (1, [0x101, 0x102]), (1, [0x101, 0x102]), (2, [0x101]))
        self.assertEqual((check.status, check.metrics), (compliance.Status.PASS, {"revisions": 2, "skipped": 0}))

    def test_the_version_wraps(self):
        check = self.check((31, [0x101]), (0, [0x101, 0x102]))
        self.assertEqual((check.status, check.metrics["revisions"]), (compliance.Status.PASS, 1))

    def test_a_skipped_version_is_reported(self):
        check = self.check((0, [0x101]), (2, [0x101, 0x102]))
        self.assertEqual((check.status, check.metrics["skipped"]), (compliance.Status.PASS, 1))

    def test_a_change_under_the_same_version_fails(self):
        self.assertEqual(self.check((0, [0x101]), (0, [0x101, 0x102])).status, compliance.Status.FAIL)

    def test_an_older_version_after_a_newer_fails(self):
        check = self.check((0, [0x101]), (1, [0x101, 0x102]), (0, [0x101]))
        self.assertEqual(check.status, compliance.Status.FAIL)
        self.assertIn("after version 1", check.detail)

    def test_a_copy_past_half_the_versions_back_fails(self):
        revisions = [(version, [0x101, 0x200 + version]) for version in range(18)]
        check = self.check(*revisions, (0, [0x101, 0x200]))
        self.assertEqual(check.status, compliance.Status.FAIL)
        self.assertIn("after version 17", check.detail)

    def test_a_table_back_after_every_version_passes(self):
        cycle = [(version % 32, [0x101, 0x200 + version % 32]) for version in range(33)]
        check = self.check(*cycle)
        self.assertEqual((check.status, check.metrics["revisions"]), (compliance.Status.PASS, 32))


class DurationFidelity(unittest.TestCase):
    def status(self, captured: float, reference: float, *prefix: float | None) -> compliance.Status:
        return compliance.check_duration_fidelity(captured, reference, bool(prefix), *prefix).status

    def test_a_long_source_holds_the_ratio(self):
        self.assertEqual(self.status(17.0, 20.0), compliance.Status.PASS)
        self.assertEqual(self.status(11.0, 20.0), compliance.Status.FAIL)
        self.assertEqual(self.status(26.0, 20.0), compliance.Status.FAIL)
        self.assertEqual(self.status(11.0, 20.0, 2.0), compliance.Status.FAIL)

    def test_a_short_source_holds_the_ratio_unless_it_joined_late(self):
        self.assertEqual(self.status(2.4, 4.4), compliance.Status.FAIL)
        self.assertEqual(self.status(1.2, 3.1), compliance.Status.FAIL)

    def test_a_short_source_that_joined_late_owes_what_followed_the_join(self):
        self.assertEqual(self.status(2.4, 4.4, 2.27), compliance.Status.PASS)
        self.assertEqual(self.status(1.2, 3.1, 2.14), compliance.Status.PASS)
        self.assertEqual(self.status(1.0, 4.4, 2.27), compliance.Status.FAIL)
        self.assertEqual(self.status(0.06, 3.1, 2.14), compliance.Status.FAIL)

    def test_a_join_without_evidence_holds_the_band(self):
        for prefix in (None, -0.5, 4.4):
            with self.subTest(prefix=prefix):
                self.assertEqual(self.status(2.4, 4.4, prefix), compliance.Status.FAIL)
                self.assertEqual(self.status(4.0, 4.4, prefix), compliance.Status.PASS)
                self.assertEqual(self.status(5.6, 4.4, prefix), compliance.Status.FAIL)


class AcquisitionPrefix(unittest.TestCase):
    """The join is measured on the first video stream; a capture without one leaves it unmeasured."""

    def prefix(self, stream_type: int, captured_pts: int, source_pts: int) -> float | None:
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for name, pts in (("capture", captured_pts), ("source", source_pts)):
                pat = tslib.long_section(0x00, 1, bytes([0, 1, 0xE0 | PMT_PID >> 8, PMT_PID & 0xFF]))
                pmt = tslib.long_section(0x02, 1, bytes([0xE1, 0x01, 0xF0, 0, stream_type, 0xE1, 0x01, 0xF0, 0]))
                pes = b"\0\0\1\xc0\0\0\x80\x80\x05" + tslib.timestamp_field(2, pts)
                packet = bytes([0x47, 0x41, 0x01, 0x10]) + pes + b"\xff" * (184 - len(pes))
                path = pathlib.Path(tmp, f"{name}.ts")
                path.write_bytes(psi(0, 0, pat) + psi(PMT_PID, 0, pmt) + packet)
                paths.append(str(path))
            return compliance.acquisition_prefix(*paths)

    def test_video_measures_the_join(self):
        self.assertEqual(self.prefix(0x1B, 2 * 90_000, 0), 2.0)

    def test_audio_only_leaves_it_unmeasured(self):
        self.assertIsNone(self.prefix(0x0F, 2 * 90_000, 0))


class PmtRevisions(unittest.TestCase):
    """read_programs models every stream any revision lists, through TSDuck's own PMT decode."""

    def programs(self, data: bytes) -> tuple[list[tuple[int, list[compliance.Stream]]], dict[int, str]]:
        with tempfile.NamedTemporaryFile(suffix=".ts") as handle:
            handle.write(data)
            handle.flush()
            return compliance.read_programs(handle.name)

    def test_a_stream_a_revision_adds_is_modelled(self):
        programs, refused = self.programs(tables((0, [0x101]), (1, [0x101, 0x102]), (2, [0x101])))
        self.assertEqual([(pcr, [s.pid for s in streams]) for pcr, streams in programs], [(0x101, [0x101, 0x102])])
        self.assertEqual(refused, {})

    def test_a_stream_type_a_revision_changes_is_refused(self):
        # Version 1 carries PID 0x102 as MPEG-1 audio (0x03) where version 0 had AAC (0x0F).
        entries = bytes([0x0F, 0xE1, 0x01, 0xF0, 0, 0x03, 0xE1, 0x02, 0xF0, 0])
        revised = tslib.long_section(0x02, 1, bytes([0xE1, 0x01, 0xF0, 0]) + entries, version=1)
        _, refused = self.programs(tables((0, [0x101, 0x102])) + psi(PMT_PID, 1, revised))
        self.assertEqual(list(refused), [0x102])

    def test_a_stream_added_as_the_clock_moves_is_refused_too(self):
        # Version 1 moves the PCR to PID 0x103, which it also adds.
        entries = b"".join(bytes([0x0F, 0xE1, pid & 0xFF, 0xF0, 0]) for pid in (0x101, 0x102, 0x103))
        revised = tslib.long_section(0x02, 1, bytes([0xE1, 0x03, 0xF0, 0]) + entries, version=1)
        _, refused = self.programs(tables((0, [0x101, 0x102])) + psi(PMT_PID, 1, revised))
        self.assertEqual(sorted(refused), [0x101, 0x102, 0x103])


if __name__ == "__main__":
    unittest.main()
