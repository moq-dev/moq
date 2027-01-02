"""Keep the MPEG-TS parallel runner's case inventory complete."""

import re
import unittest
from pathlib import Path

SCRIPT = Path("test/ts/parallel.sh").read_text()
EXPECTED = {
    "validation": {
        "controls",
        "pair-controls",
        "compliance",
        "fragment-pes",
        "private-pes",
        "mpeg2",
        "pmt-revision",
        "audio-scte35",
        "sections-clock",
        "pes-clock",
        "passthrough-capture",
        "passthrough-mpts",
        "late-join",
        "splice-back",
        "splice-forward",
        "restart",
        "keyframe-bursts",
        "broadcast-cpb",
        "full-leak",
        "full-multiplex",
        "headroom",
        "open-gop",
        "eit",
        "tstd",
        "table-alignment",
        "release-timing",
        "passthrough-release-timing",
        "congested",
        "overflowing",
        "passthrough-overflowing",
        "long-recovery",
    },
    "coverage": {
        "hevc",
        "opus",
        "eac3",
        "clock-wrap",
        "captures",
        "srt",
        "srt-passthrough",
        "srt-release-timing",
        "srt-passthrough-release-timing",
        "srt-squeeze",
        "srt-passthrough-squeeze",
    },
}


def cases(mode: str, script: str = SCRIPT) -> set[str]:
    match = re.search(rf"(?ms)^    {mode}\)\n        cases=\(\n(.*?)^        \)", script)
    assert match, f"missing {mode} case list"
    return set(re.findall(r"^            ([a-z0-9-]+)$", match.group(1), re.M))


class ParallelCases(unittest.TestCase):
    def test_every_ci_case_is_guarded(self) -> None:
        for mode, expected in EXPECTED.items():
            self.assertEqual(cases(mode), expected)

    def test_every_case_has_a_dispatch_arm(self) -> None:
        arms = set(re.findall(r"^        ([a-z0-9-]+)\) ", SCRIPT, re.M))
        self.assertEqual(arms, set().union(*EXPECTED.values()))

    def test_dropping_a_case_is_rejected(self) -> None:
        shortened = SCRIPT.replace("            long-recovery\n", "")
        self.assertNotEqual(cases("validation", shortened), EXPECTED["validation"])


if __name__ == "__main__":
    unittest.main()
