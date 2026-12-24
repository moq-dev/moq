#!/usr/bin/env python3
"""Check a TS round-trip with GStreamer's demuxer, independent of FFmpeg, TSDuck and this harness.

    ./gst.py source.ts capture.ts [--report-json out.json]

compliance.py and the export's scheduler were written here, and FFmpeg's demuxer already grades
the decode, so a misreading they share would pass. GStreamer's `tsdemux` reads the PAT, PMT, PCR
and PES of each file on its own, and `parsebin` frames each elementary stream with GStreamer's
parsers. The capture must then carry the source's streams with the same codec parameters, every
access unit of each from its first to the source's last, at the source's presentation times less
one offset shared by every stream (A/V sync), and each stream's decode times must never go back.

Where GStreamer has a decoder that shares no code with FFmpeg for every stream (openh264 for
H.264, faad or fdk-aac for AAC, libopus for Opus; never gst-libav, which is FFmpeg), the capture
is also decoded through `decodebin`: each stream must decode to nonempty raw output through EOS,
and the video to one picture for each it carries. HEVC and E-AC-3 have no such decoder, so their
captures are graded on the coded units alone.
"""

import argparse
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from fractions import Fraction

import tslib

# GStreamer carries the 90 kHz timestamps in nanoseconds, rounded.
TICK = Fraction(1, 90_000)
# A one-tick difference as GStreamer reports it: it truncates each time to a nanosecond, and a
# unit's time is compared through the offset between two others.
TOLERANCE = TICK + Fraction(2, 1_000_000_000)
# Coded media GStreamer decodes without FFmpeg, as `media()` names it.
DECODABLE = {("video/x-h264", None), ("audio/mpeg", "4"), ("audio/x-opus", None)}
# Caps fields that describe the coded stream rather than how a parser happened to frame it.
CAPS_KEYS = ("width", "height", "framerate", "rate", "channels", "profile", "mpegversion", "layer")


# A stream sent ahead of the others (video goes out up to the export's delay early) must not fill
# its queue while another waits to preroll, which would stall the demuxer's one thread.
UNBOUNDED = ["queue", "max-size-buffers=0", "max-size-bytes=0", "max-size-time=0"]


class Failure(Exception):
    def __init__(self, check, detail):
        self.check = check
        super().__init__(f"{check}: {detail}")


@dataclass
class Stream:
    sink: str
    caps: str = ""
    # Each access unit's presentation time, and its decode time where it carries one, in order.
    times: list[Fraction] = field(default_factory=list)
    decode: list[Fraction] = field(default_factory=list)

    def media(self):
        """The caps' media type, without its features, and the coded parameters among its fields."""
        # A hardware decoder's type carries where its buffers live, as in `video/x-raw(memory:GLMemory)`,
        # and that list can hold commas of its own.
        kind, _, rest = re.sub(r"^([^,(]+)\([^)]*\)", r"\1", self.caps).partition(",")
        fields = dict(re.findall(r"(\w[\w-]*)=\([^)]*\)([^,]+)", rest))
        return kind.strip(), {k: fields[k].strip() for k in CAPS_KEYS if k in fields}


def time(value):
    h, m, s = value.split(":")
    return Fraction(int(h) * 3600 + int(m) * 60) + Fraction(s)


def elementary_pids(path):
    """Every elementary PID any PMT of the file lists, so each gets a sink."""
    pids = set()
    for pkt in tslib.read(path):
        section = tslib.single_section(pkt)
        if section and section[0] == 0x02:
            pids |= {pid for _, pid, _ in tslib.pmt(section)[1]}
    if not pids:
        raise Failure("pmt", f"{path} lists no elementary stream")
    return pids


def decodable(stream):
    kind, params = stream.media()
    return (kind, params.get("mpegversion")) in DECODABLE


def demux(path, decode=False):
    """[Stream] as GStreamer's tsdemux and parsers deliver them, one per elementary PID, or with
    `decode` as its decoders deliver them.

    Each unit's timestamps come from the debug log of the pad pushing it into its sink: `-v`'s
    last-message notifications coalesce under load and drop units."""
    count = len(elementary_pids(path))
    pipeline = ["filesrc", f"location={path}", "!", "tsdemux", "name=d"]
    for n in range(count):
        tail = ["parsebin", "!", "decodebin"] if decode else ["parsebin"]
        pipeline += ["d.", "!", *UNBOUNDED, "!", *tail, "!", "fakesink", f"name=s{n}", "sync=false"]
    env = {**os.environ, "GST_DEBUG": "basesink:5,GST_SCHEDULING:5", "GST_DEBUG_NO_COLOR": "1"}
    result = subprocess.run(
        ["gst-launch-1.0", *pipeline], capture_output=True, text=True, check=False, timeout=600, env=env
    )
    log = result.stdout + result.stderr
    errors = [line for line in log.splitlines() if line.startswith(("ERROR", "WARNING"))]
    if result.returncode or errors or "Got EOS" not in log:
        raise Failure("demux", f"gst-launch-1.0 exited {result.returncode} on {path}: {' / '.join(errors)}")
    sinks = {f"s{n}": Stream(f"s{n}") for n in range(count)}
    for line in log.splitlines():
        if m := re.search(r"default_query:<(s\d+)> Checking if requested caps (.*) are a subset of", line):
            sinks[m[1]].caps = m[2]
        elif m := re.search(r"<(s\d+):sink> calling chainfunction .* pts (\S+), dts (\S+), dur", line):
            sinks[m[1]].times.append(time(m[2]))
            if m[3] != "none":
                sinks[m[1]].decode.append(time(m[3]))
    if any(not s.caps or not s.times for s in sinks.values()):
        raise Failure("demux", f"{path}: GStreamer delivered fewer than its {count} streams, or one empty")
    return list(sinks.values())


def grade(source, capture):
    src, cap = demux(source), demux(capture)
    pairs = []
    for label, streams in (("source", src), ("capture", cap)):
        streams.sort(key=lambda s: (not s.media()[0].startswith("video/"), s.media()[0], sorted(s.media()[1].items())))
    if [s.media() for s in src] != [s.media() for s in cap]:
        raise Failure("streams", f"source carries {[s.media() for s in src]}, capture {[s.media() for s in cap]}")
    pairs = list(zip(src, cap))

    # Each stream's units in presentation order. The capture must reach the source's last video
    # picture, which pins the offset every stream must share.
    for label, stream in [("source", s) for s in src] + [("capture", s) for s in cap]:
        if any(b < a for a, b in zip(stream.decode, stream.decode[1:])):
            raise Failure("timestamps", f"the {label}'s {stream.media()[0]} decode times go back")
        stream.times.sort()
    video = pairs[0]
    if len(video[1].times) > len(video[0].times):
        raise Failure("units", "the capture holds more units than its source")
    offset = video[1].times[-1] - video[0].times[-1]
    report = {"offset_seconds": float(offset), "streams": {}}
    for s, c in pairs:
        kind = s.media()[0]
        first = next((i for i, t in enumerate(s.times) if abs(t + offset - c.times[0]) <= TOLERANCE), None)
        if first is None:
            raise Failure("sync", f"the capture's first {kind} unit is at no source time {float(offset):+.6f} s off")
        tail = s.times[first:]
        if len(tail) != len(c.times) or any(abs(a + offset - b) > TOLERANCE for a, b in zip(tail, c.times)):
            missing = len(tail) - len(c.times)
            raise Failure(
                "units", f"the capture's {kind} is not every source unit from its first to the last ({missing:+} short)"
            )
        report["streams"][kind] = {"units": len(c.times), "source_units": len(s.times)}

    if not all(decodable(c) for c in cap):
        report["decoded"] = None
        return report
    decoded = demux(capture, decode=True)
    decoded.sort(key=lambda s: not s.media()[0].startswith("video/"))
    if [d.media()[0] for d in decoded] != ["video/x-raw"] + ["audio/x-raw"] * (len(cap) - 1):
        raise Failure("decode", f"the capture decodes to {[d.media()[0] for d in decoded]}")
    if len(decoded[0].times) != len(cap[0].times):
        raise Failure("decode", f"the capture's {len(cap[0].times)} pictures decode to {len(decoded[0].times)}")
    report["decoded"] = {d.media()[0]: len(d.times) for d in decoded}
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("source")
    parser.add_argument("capture")
    parser.add_argument("--report-json")
    args = parser.parse_args()
    print("### independent demux (GStreamer tsdemux + parsebin)")
    try:
        report = {"status": "PASS", **grade(args.source, args.capture)}
    except Failure as err:
        report = {"status": "FAIL", "check": err.check, "detail": str(err)}
    if args.report_json:
        with open(args.report_json, "w") as f:
            json.dump(report, f, indent=2)
    for kind, s in report.get("streams", {}).items():
        print(f"  PASS  {kind}: {s['units']} of {s['source_units']} units, in sync")
    if report.get("decoded"):
        print("  PASS  decoded: " + ", ".join(f"{n} {kind} buffers" for kind, n in report["decoded"].items()))
    elif "decoded" in report:
        print("  SKIP  decoded: GStreamer has no decoder independent of FFmpeg for every stream")
    if report["status"] != "PASS":
        print(f"  FAIL  {report['detail']}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
