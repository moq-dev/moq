import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(DIR.parent / "ts"))

import tslib  # noqa: E402


class Revise(unittest.TestCase):
    def test_each_period_revises_the_pmt_and_sdt(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "source.ts"
            subprocess.run(
                ["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=25", "-t", "5"]
                + ["-c:v", "libx264", "-preset", "ultrafast", "-metadata", "service_name=steady00"]
                + ["-sdt_period", "0.5", "-pat_period", "0.2", "-f", "mpegts", str(source)],
                check=True,
            )
            revised = subprocess.run(
                [sys.executable, str(DIR / "revise.py"), "--period", "2"],
                input=source.read_bytes(),
                capture_output=True,
                check=True,
            ).stdout
            self.assertEqual(len(revised), source.stat().st_size)
        tables = {}
        for packet in tslib.packets(revised):
            section = tslib.single_section(packet)
            if section and section[0] in (0x02, 0x42):
                self.assertEqual(tslib.crc32_mpeg(section), 0)
                tables.setdefault(section[0], []).append(section)
        pmts = {tslib.version(s): [pid for _, pid, _ in tslib.pmt(s)[1]] for s in tables[0x02]}
        self.assertEqual(sorted(pmts), [0, 1, 2])
        self.assertNotIn(0x1FF0, pmts[0])
        self.assertIn(0x1FF0, pmts[1])
        self.assertNotIn(0x1FF0, pmts[2])
        names = {tslib.version(s): s for s in tables[0x42]}
        self.assertIn(b"steady01", names[1])
        self.assertIn(b"steady02", names[2])


if __name__ == "__main__":
    unittest.main()
