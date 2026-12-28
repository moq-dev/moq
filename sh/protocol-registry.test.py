"""Mutation checks against the same documents the linter reads in the workspace."""

import runpy
import shutil
import tempfile
import unittest
from pathlib import Path

registry = runpy.run_path(str(Path(__file__).with_name("protocol-registry.py")))
ROOT = registry["ROOT"]
LITE, QMUX, INTEROP = (registry[name] for name in ("LITE", "QMUX", "INTEROP"))
check = registry["check"]


class RegistryTest(unittest.TestCase):
    def test_repository(self):
        check(ROOT)

    def test_drift(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            shutil.copytree(ROOT / "vectors/protocol", root / "vectors/protocol")
            for path in (LITE, QMUX, INTEROP):
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / path, root / path)

            for path, before, after in [
                (LITE, "`NO_ERROR` | Clean", "`OK` | Clean"),
                (LITE, "`0x33` | `NOT_FOUND`", "`0x33` | `UNSUPPORTED_EXTENSION`"),
                (LITE, "`0x9` | Datagrams", "`0xf` | Datagrams"),
                (LITE, "`0x3` | Announce", "`0x1` | Announce"),
                (LITE, "[Role](#role-parameter)", "[Hop](#role-parameter)"),
                (LITE, "`moq-lite-08-wip` for this draft", "`moq-lite-07` for this draft"),
                (LITE, "### Session Error Codes", "### Removed"),
                (LITE, "| `0x2` | Subscribe", "| `0x2` | Subscribe | Subscriber |\n| `0x2` | Subscribe"),
                (LITE, "| `0x2` | Subscribe", "| `0xf` | Extra | Subscriber |\n| `0x2` | Subscribe"),
                (LITE, "| `0x2` | Subscribe | Subscriber |\n", ""),
                (LITE, "`Message Length <= 65,535`", "`Message Length <= 65,536`"),
                (LITE, "8,192 bytes UTF-8", "8,193 bytes UTF-8"),
                (QMUX, "default and minimum 16,382", "default and minimum 16,384"),
                (QMUX, "initially 16384", "initially 16382"),
                (QMUX, "`qmux-02` for draft", "`qmux-03` for draft"),
                (INTEROP, "0x4000-0x7FFF", "0x4000-0x8000"),
                (INTEROP, "larger than 64 KiB", "larger than 65 KiB"),
                (INTEROP, "within 65535 bytes", "within 65536 bytes"),
                (INTEROP, "0x40B72", "0x40B74"),
                (INTEROP, "LOC's `TIMESCALE` (`0x08`)", "LOC's `TIMESCALE` (`0x06`)"),
                ("vectors/protocol/lite.json", '"Probe": 4', '"Probe": 4, "Probe": 4'),
            ]:
                with self.subTest(path=path, change=before):
                    file = root / path
                    original = file.read_text()
                    self.assertIn(before, original)
                    file.write_text(original.replace(before, after, 1))
                    try:
                        with self.assertRaises(ValueError):
                            check(root)
                    finally:
                        file.write_text(original)


if __name__ == "__main__":
    unittest.main()
