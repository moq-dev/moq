#!/usr/bin/env python3
"""Grade a captured transcode with FFmpeg, never this repository's own parsers.

Usage: check.py FILE [--video codec=h264,size=1280x720,fps=30[,rows=alike]]... [--audio codec=opus]...

Every source clip flashes white and beeps for the first 100 ms of each second, so the
capture alone tells how far its audio sits from its picture. `rows=alike` is for a source of
moving vertical bars: its rows differ only where interlaced fields are woven into one frame.
"""

import argparse
import json
import re
import statistics
import subprocess
import sys

# ITU-R BT.1359-1: viewers notice sound more than 45 ms early or 125 ms late.
EARLY, LATE = 0.045, 0.125
# Shorter captures hold too few flashes to compare. The clips run 20 s.
SECONDS = 8


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


# FFmpeg's default 5 MB can pass before the first audio, whose packets then come back untimed.
PROBE = ("-probesize", "100M", "-analyzeduration", "10M")


def probe(path, *args):
    return json.loads(run("ffprobe", "-v", "error", *PROBE, "-of", "json", *args, path))


def levels(path, stream, chain, key):
    """(time, level) for each frame `chain` measures, on the container's clock."""
    kind = "-af" if chain.startswith("a") else "-vf"
    printer = "ametadata" if kind == "-af" else "metadata"
    text = run(
        "ffmpeg", "-v", "error", *PROBE, "-copyts", "-i", path, "-map", f"0:{stream}",
        kind, f"{chain},{printer}=print:key={key}:file=-", "-fps_mode", "passthrough", "-f", "null", "-",
    )  # fmt: skip
    times = [float(t) for t in re.findall(r"pts_time:(\S+)", text)]
    values = [float(v) for v in re.findall(rf"{re.escape(key)}=(\S+)", text)]
    if len(times) != len(values):
        sys.exit(f"{path}: stream {stream}: {len(times)} times for {len(values)} levels")
    return list(zip(times, values))


def weave(path, stream):
    """The most any frame's rows differ from the rows two below, as a mean of 8-bit levels."""
    chain = (
        f"[0:{stream}]format=gray,split[a][b];[a]crop=iw:ih-2:0:0[a];[b]crop=iw:ih-2:0:2[b];"
        "[a][b]blend=all_mode=difference,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-"
    )
    text = run("ffmpeg", "-v", "error", *PROBE, "-i", path, "-filter_complex", chain, "-f", "null", "-")
    return max(float(v) for v in re.findall(r"YAVG=(\S+)", text))


def onsets(samples, threshold):
    """Times the level rises past `threshold`, ignoring a capture that opens above it."""
    return [b[0] for a, b in zip(samples, samples[1:]) if a[1] < threshold <= b[1]]


def continuity(path, stream):
    """The stream's packet times: its span, median step and widest step."""
    packets = probe(path, "-select_streams", str(stream), "-show_entries", "packet=pts_time")["packets"]
    times = sorted(float(p["pts_time"]) for p in packets)
    steps = [b - a for a, b in zip(times, times[1:])]
    return times[-1] - times[0], statistics.median(steps), max(steps)


def fields(text):
    return dict(pair.split("=", 1) for pair in text.split(","))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("path")
    parser.add_argument("--video", action="append", default=[], type=fields)
    parser.add_argument("--audio", action="append", default=[], type=fields)
    args = parser.parse_args()

    streams = probe(args.path, "-show_streams")["streams"]
    failures = []

    def expect(ok, message):
        if not ok:
            failures.append(message)

    clocks = {}
    for kind, wanted in (("video", args.video), ("audio", args.audio)):
        found = [s for s in streams if s["codec_type"] == kind]
        for want in wanted:
            match = [
                s
                for s in found
                if s["codec_name"] == want["codec"]
                and ("size" not in want or f"{s['width']}x{s['height']}" == want["size"])
            ]
            label = " ".join([kind, *(want[key] for key in ("codec", "size", "fps") if key in want)])
            if len(match) != 1:
                have = [f"{s['codec_name']} {s.get('width', '')}x{s.get('height', '')}" for s in found]
                expect(False, f"{label}: matched {len(match)} of {have}")
                continue
            stream = match[0]
            span, step, gap = continuity(args.path, stream["index"])
            expect(span >= SECONDS, f"{label}: only {span:.2f} s")
            # A dropped frame or audio packet leaves twice the usual step.
            expect(gap < 1.9 * step, f"{label}: a {gap * 1000:.0f} ms gap between {step * 1000:.0f} ms packets")
            if kind == "video":
                expect(
                    stream.get("field_order", "progressive") == "progressive", f"{label}: {stream.get('field_order')}"
                )
                if "fps" in want:
                    expect(abs(step * float(want["fps"]) - 1) < 0.05, f"{label}: {1 / step:.2f} fps")
                if "rows" in want:
                    # A progressive picture leaves codec noise, under one level.
                    level = weave(args.path, stream["index"])
                    print(f"{label}: rows differ by up to {level:.3f} levels")
                    expect(level < 1, f"{label}: fields woven {level:.2f} levels apart")
                times = onsets(levels(args.path, stream["index"], "signalstats", "lavfi.signalstats.YAVG"), 190)
            else:
                chain = "aresample=48000,asetnsamples=240,astats=metadata=1:reset=1"
                times = onsets(levels(args.path, stream["index"], chain, "lavfi.astats.Overall.RMS_level"), -30)
            expect(len(times) >= SECONDS - 1, f"{label}: only {len(times)} flashes or beeps")
            clocks[label] = times
            print(
                f"{label}: {span:.2f} s, {1 / step:.2f} packets/s, widest step {gap * 1000:.1f} ms, {len(times)} marks"
            )

    for video, flashes in clocks.items():
        for audio, beeps in clocks.items():
            if not (video.startswith("video") and audio.startswith("audio") and flashes and beeps):
                continue
            offsets = [min((beep - flash for beep in beeps), key=abs) for flash in flashes]
            offsets = [offset for offset in offsets if abs(offset) < 0.5]
            if not offsets:
                expect(False, f"{audio} never lines up with {video}")
                continue
            low, high = min(offsets), max(offsets)
            print(f"{audio} against {video}: {low * 1000:+.0f} to {high * 1000:+.0f} ms")
            expect(
                -EARLY <= low and high <= LATE, f"{audio} is {low * 1000:+.0f} to {high * 1000:+.0f} ms from {video}"
            )

    for failure in failures:
        print(f"FAIL {failure}", file=sys.stderr)
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
