#!/usr/bin/env python3
"""Split a capture that crossed a squeeze into the evidence of loss and the interval after it.

    ./recovery.py source.ts capture.ts --after 14 --out intact.ts [--passthrough]

The path lost media on purpose, so the capture as a whole cannot be the source. What it owes is
that the loss happened, and that the source comes through intact once the path is restored:

- Loss: some source access unit, of any stream, between the capture's first and last of that
  stream is missing from it, by presentation time (the export keeps the source's, to the tick
  its microsecond timeline floors to), or the squeeze tested no recovery.
- Recovery: the capture must carry the source's first video keyframe at least `--after` seconds
  past the source's first picture, to the tick; from it, `--out` gets the capture's packets
  through EOF. A semantic capture's are preceded by
  the PAT and PMT in force there, so the graders read it as a late join; a passthrough capture's
  are left in place, since passthrough.py places every packet against the source.

The graders then hold `--out` to the source as they hold a clean capture.
"""

import argparse
import json
import subprocess
import sys

import tslib

PAT_PID = 0
H264, HEVC = 0x1B, 0x24


def elapsed(pts, base):
    """Seconds from `base` to `pts`, across a 33-bit wrap."""
    return tslib.delta(pts, base) / 90_000


def units(path):
    """{(codec, n): [PTS]} of each access unit, the nth stream of that codec, as FFmpeg frames them.

    By access unit rather than PES: the export packs audio frames into PES of its own sizes."""
    probe = subprocess.run(
        ["ffprobe", "-v", "error", "-show_entries", "stream=index,codec_name:packet=stream_index,pts"]
        + ["-of", "json", path],
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(probe.stdout)
    keys, seen = {}, {}
    for stream in info.get("streams", []):
        codec = stream.get("codec_name", "?")
        n = seen[codec] = seen.get(codec, -1) + 1
        keys[stream["index"]] = (codec, n)
    out = {key: [] for key in keys.values()}
    for packet in info.get("packets", []):
        if "pts" in packet:
            out[keys[packet["stream_index"]]].append(packet["pts"])
    return {key: sorted(pts) for key, pts in out.items()}


def lost(source, capture):
    """[(codec, units owed, [PTS lost])] for each stream the capture carries."""
    out = []
    src, cap = units(source), units(capture)
    for key, held in cap.items():
        if key not in src or not held:
            continue
        # On the 33-bit circle, so a capture across the wrap compares as its source does.
        near = {(t + d) % tslib.STAMP_WRAP for t in held for d in (-1, 0, 1)}
        owed = [t for t in src[key] if tslib.delta(t, held[0]) >= -1 and tslib.delta(held[-1], t) >= -1]
        out.append((key[0], len(owed), [t for t in owed if t % tslib.STAMP_WRAP not in near]))
    return out


def video(packets):
    """(PID, stream_type) of the first H.264 or HEVC stream any PMT lists, and the PMT PIDs."""
    pmt_pids = set()
    for pkt in packets:
        section = tslib.single_section(pkt)
        if section is None:
            continue
        if tslib.pid(pkt) == PAT_PID and section[0] == 0x00:
            pmt_pids |= set(tslib.pat(section).values())
        elif section[0] == 0x02:
            for stream_type, pid, _ in tslib.pmt(section)[1]:
                if stream_type in (H264, HEVC):
                    return pid, stream_type, pmt_pids | {tslib.pid(pkt)}
    raise ValueError("no PMT lists an H.264 or HEVC stream")


def keyframe(pkt, stream_type):
    """Whether the PES `pkt` starts carries an IDR (H.264) or IRAP (HEVC) picture in its packet."""
    data = tslib.payload(pkt)
    if len(data) < 9:
        return False
    data = data[9 + data[8] :]
    at = data.find(b"\0\0\1")
    while at >= 0 and at + 3 < len(data):
        nal = data[at + 3]
        if stream_type == H264 and nal & 0x1F == 5 or stream_type == HEVC and 16 <= nal >> 1 & 0x3F <= 21:
            return True
        at = data.find(b"\0\0\1", at + 3)
    return False


def pictures(packets, pid, stream_type):
    """[(index, PTS, keyframe)] of each picture's first packet."""
    out = []
    for i, pkt in enumerate(packets):
        if tslib.pid(pkt) == pid and tslib.pusi(pkt) and (times := tslib.pes_times(pkt)):
            out.append((i, times[0], keyframe(pkt, stream_type)))
    return out


def cut(src, cap, base, after):
    """(PTS of the first source keyframe `after` seconds past `base`, or None; index of the
    capture's picture of it, to the tick, or None)."""
    want = next((pts for _, pts, key in src if key and elapsed(pts, base) >= after), None)
    if want is None:
        return None, None
    return want, next((i for i, pts, key in cap if key and abs(tslib.delta(pts, want)) <= 1), None)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("source")
    parser.add_argument("capture")
    parser.add_argument("--after", type=float, required=True, help="seconds past the source's first picture")
    parser.add_argument("--out", required=True, help="where the capture's intact interval goes")
    parser.add_argument("--passthrough", action="store_true", help="leave the interval's packets in place")
    args = parser.parse_args()

    print("### recovery from the squeeze")
    source, capture = tslib.read(args.source), tslib.read(args.capture)
    pid, stream_type, _ = video(source)
    src = pictures(source, pid, stream_type)
    cap_pid, cap_type, pmt_pids = video(capture)
    cap = pictures(capture, cap_pid, cap_type)
    if not src or not cap:
        print("  FAIL  the capture or its source carries no pictures")
        return 1

    base = src[0][1]
    losses = lost(args.source, args.capture)
    for codec, owed, missing in losses:
        span = f", from {elapsed(missing[0], base):.3f} s to {elapsed(missing[-1], base):.3f} s" if missing else ""
        print(f"  {codec}: lost {len(missing)} of the {owed} units it spans{span}")
    if not any(missing for _, _, missing in losses):
        print("  FAIL  the capture lost no access unit of any stream: the squeeze tested no recovery")
        return 1

    want, start = cut(src, cap, base, args.after)
    if want is None:
        print(f"  FAIL  the source has no keyframe from {args.after:g} s on")
        return 1
    if start is None:
        print(f"  FAIL  the capture lacks the source's keyframe at {elapsed(want, base):.3f} s: it never recovered")
        return 1
    tables = []
    if not args.passthrough:
        # The PAT and PMT in force at the cut: the last of each before it.
        for pids in ({PAT_PID}, pmt_pids):
            table = next((p for p in reversed(capture[:start]) if tslib.pid(p) in pids and tslib.pusi(p)), None)
            if table is None:
                print("  FAIL  the capture carries no PAT or PMT before its intact interval")
                return 1
            tables.append(table)
    with open(args.out, "wb") as f:
        f.write(b"".join(tables + capture[start:]))
    packets = len(capture) - start
    print(f"  intact from {elapsed(want, base):.3f} s of the source: {packets} packets graded as a capture")
    return 0


if __name__ == "__main__":
    sys.exit(main())
