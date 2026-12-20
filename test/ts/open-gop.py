#!/usr/bin/env python3
"""Grade whether an open-GOP H.264 stream keeps its leading pictures through a round-trip.

    ./open-gop.py source.ts capture.ts

An open-GOP recovery point is a non-IDR I picture flagged by a recovery-point SEI. The
pictures that follow it in decode order but are presented before it, its leading
pictures, reference the previous GOP, so only a viewer that already holds that GOP can
decode them. A viewer playing continuously needs every one of them, in decode order.
A join or delivery gap trims that recovery group's orphan leading pictures.
Every continuous group keeps all of them.

Access units are matched by their slice data. That makes the comparison indifferent to
the parameter sets and delimiters the round-trip may re-insert and to the timestamp
rebase, and exact about order: each delivered segment starts at a random-access
point and omits only that recovery group's leading pictures.

Hard checks: the source is open GOP with leading pictures (else nothing here is tested),
the capture follows that delivery rule with DTS strictly increasing, and every captured
picture keeps the presentation offset the source gave it, which is what makes a leading
picture leading. Shape checks, reported and failing only under `--strict`: whether each
exported random-access point carries the random_access_indicator and keeps its
recovery-point SEI, and whether any access unit is stamped to decode after it presents.

Exit status is 0 when every hard check passes, 1 otherwise.
"""

import argparse
import hashlib
import sys
from dataclasses import dataclass

import tslib

HARD, SHAPE = "hard", "shape"
AVC_STREAM_TYPE = 0x1B
NAL_SLICE, NAL_IDR, NAL_SEI = 1, 5, 6
SEI_RECOVERY_POINT = 6
# Two recovery points with leading pictures is the least that crosses a GOP boundary
# the fixture did not start at, which the first GOP after an IDR never does.
MIN_RECOVERY_POINTS = 2
# The round-trip carries time in microseconds, so a 90 kHz tick can come back one off.
PTS_TOLERANCE = 1


@dataclass
class AccessUnit:
    key: bytes  # digest of the slice NAL units, which the round-trip must not touch
    pts: int
    dts: int
    rai: bool  # random_access_indicator on the packet that starts the PES
    idr: bool
    recovery: bool  # carries a recovery-point SEI


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def packets(path):
    try:
        return tslib.read(path)
    except ValueError as err:
        fail(f"{path}: {err}")


def video_pid(path, pkts):
    pmt = None
    for pkt in pkts:
        pid = tslib.pid(pkt)
        if pmt is None and pid == 0 and (sec := tslib.section(pkt)):
            pmt = next(iter(tslib.pat(sec).values()), None)
        elif pid == pmt and (sec := tslib.section(pkt)):
            for stream_type, es, _ in tslib.pmt(sec)[1]:
                if stream_type == AVC_STREAM_TYPE:
                    return es
            fail(f"{path}: the PMT lists no H.264 stream")
    fail(f"{path}: no PAT/PMT found")


def nal_units(es):
    """NAL units of an Annex-B elementary stream, without their start codes."""
    starts = []
    i = es.find(b"\x00\x00\x01")
    while i >= 0:
        starts.append(i + 3)
        i = es.find(b"\x00\x00\x01", i + 3)
    for n, start in enumerate(starts):
        end = starts[n + 1] - 3 if n + 1 < len(starts) else len(es)
        nal = es[start:end].rstrip(b"\x00")
        if nal:
            yield nal


def has_recovery_point(nal):
    """True if an SEI NAL carries a recovery-point message (payload type 6)."""
    rbsp = nal[1:].replace(b"\x00\x00\x03", b"\x00\x00")
    i = 0
    try:
        while i < len(rbsp) and rbsp[i] != 0x80:
            kind = size = 0
            while rbsp[i] == 0xFF:
                kind, i = kind + 255, i + 1
            kind, i = kind + rbsp[i], i + 1
            while rbsp[i] == 0xFF:
                size, i = size + 255, i + 1
            size, i = size + rbsp[i], i + 1
            if kind == SEI_RECOVERY_POINT:
                return True
            i += size
    except IndexError:
        fail("an SEI NAL ends inside a message header")
    return False


def access_units(path):
    """One AccessUnit per video PES (the exporter and ffmpeg both write one AU per PES)."""
    pkts = packets(path)
    pid = video_pid(path, pkts)
    pes = []
    for pkt in pkts:
        if tslib.pid(pkt) != pid or not (body := tslib.payload(pkt)):
            continue
        if pkt[1] & 0x40:
            rai = bool(pkt[3] & 0x20 and pkt[4] and pkt[5] & 0x40)
            pes.append((rai, bytearray(body)))
        elif pes:
            pes[-1][1].extend(body)
    units = []
    for rai, b in pes:
        if b[:3] != b"\x00\x00\x01" or not b[7] & 0x80:
            fail(f"{path}: a video PES carries no PTS")
        pts = tslib.timestamp(b[9:14])
        dts = tslib.timestamp(b[14:19]) if b[7] & 0x40 else pts
        digest, idr, recovery = hashlib.sha1(), False, False
        for nal in nal_units(bytes(b[9 + b[8] :])):
            kind = nal[0] & 0x1F
            if kind in (NAL_SLICE, NAL_IDR):
                digest.update(nal)
            idr |= kind == NAL_IDR
            recovery |= kind == NAL_SEI and has_recovery_point(nal)
        units.append(AccessUnit(digest.digest(), pts, dts, rai, idr, recovery))
    return units


def is_rap(unit):
    return unit.idr or unit.recovery


def leading(units):
    """Per random-access point index, the indices of its leading pictures."""
    out, rap = {}, None
    for i, unit in enumerate(units):
        if is_rap(unit):
            rap = i
            out[rap] = []
        elif rap is not None and tslib.delta(unit.pts, units[rap].pts) < 0:
            out[rap].append(i)
    return out


def align(source, captured, leads):
    """Match every AU, omitting leading pictures only at a join or a later RAP after lost media."""
    for start in [i for i, unit in enumerate(source) if captured and unit.key == captured[0].key and is_rap(unit)]:
        position = start
        omitted = set(leads.get(start, []))
        indices = []
        recoveries = {0: start}
        for index, unit in enumerate(captured):
            while position in omitted:
                position += 1
            if position >= len(source) or source[position].key != unit.key:
                resume = next(
                    (i for i in range(position + 1, len(source)) if source[i].key == unit.key and is_rap(source[i])),
                    None,
                )
                if resume is None:
                    break
                position = resume
                omitted = set(leads.get(resume, []))
                recoveries[index] = resume
            indices.append(position)
            position += 1
        else:
            return indices, recoveries
    return None


def main():
    ap = argparse.ArgumentParser(description="Grade open-GOP leading pictures across a TS round-trip.")
    ap.add_argument("source", help="TS that was published")
    ap.add_argument("capture", help="TS the subscriber exported")
    ap.add_argument("--strict", action="store_true", help="fail on shape checks too")
    args = ap.parse_args()

    src = access_units(args.source)
    cap = access_units(args.capture)
    results = []

    def check(name, severity, ok, detail):
        results.append((name, severity, ok, detail))

    src_leading = leading(src)
    open_rps = [i for i, lead in src_leading.items() if lead and not src[i].idr]
    check(
        "fixture",
        HARD,
        len(open_rps) >= MIN_RECOVERY_POINTS,
        f"source: {len(src)} AUs, {len(open_rps)} non-IDR recovery point(s) with "
        f"{sum(len(src_leading[i]) for i in open_rps)} leading picture(s)",
    )

    matched = align(src, cap, src_leading)
    if matched is None:
        check(
            "decode-order", HARD, False, "capture differs from source beyond orphan leading pictures at delivery breaks"
        )
    else:
        indices, recoveries = matched
        backwards = [i for i in range(1, len(cap)) if tslib.delta(cap[i].dts, cap[i - 1].dts) <= 0]
        detail = f"{len(cap)} AUs in source order, {len(recoveries)} delivery recovery group(s)"
        if backwards:
            detail += f"; DTS does not advance at {len(backwards)} AU(s), first at {backwards[0]}"
        check("decode-order", HARD, not backwards, detail)

        # A delivery break may rebase the schedule, but every retained picture
        # keeps its source PTS offset within that delivered segment.
        moved = []
        anchor = 0
        for i, original in enumerate(indices):
            if i in recoveries:
                anchor = i
            if (
                abs(tslib.delta(cap[i].pts, cap[anchor].pts) - tslib.delta(src[original].pts, src[indices[anchor]].pts))
                > PTS_TOLERANCE
            ):
                moved.append(i)
        positions = {original: i for i, original in enumerate(indices)}
        recovery_groups = set(recoveries.values())
        kept = {
            positions[rap]: [positions[j] for j in lead if j in positions]
            for rap, lead in src_leading.items()
            if rap in positions and rap not in recovery_groups
        }
        owed = sum(sum(j <= indices[-1] for j in src_leading[indices[i]]) for i in kept)
        found = sum(1 for i, lead in kept.items() for j in lead if tslib.delta(cap[j].pts, cap[i].pts) < 0)
        crossed = sum(bool(lead) and not src[indices[i]].idr for i, lead in kept.items())
        ok = not moved and found == owed and crossed >= MIN_RECOVERY_POINTS
        detail = (
            f"{found}/{owed} continuous leading picture(s) across {crossed} recovery point(s); "
            f"{len(recoveries)} orphan sets trimmed"
        )
        if moved:
            detail += f"; {len(moved)} AU(s) presented away from the source offset, first at {moved[0]}"
        if crossed < MIN_RECOVERY_POINTS:
            detail += f"; fewer than {MIN_RECOVERY_POINTS} continuous recovery points"
        check("leading-pictures", HARD, ok, detail)

        raps = [i for i in range(len(cap)) if is_rap(src[indices[i]])]
        flagged = [i for i in raps if cap[i].rai]
        stray = [i for i in range(len(cap)) if cap[i].rai and not is_rap(src[indices[i]])]
        detail = f"{len(flagged)}/{len(raps)} random-access AU(s) flagged"
        if stray:
            detail += f"; {len(stray)} non-random-access AU(s) flagged too"
        check("random-access-indicator", SHAPE, len(flagged) == len(raps) and not stray, detail)

        rps = [i for i in raps if src[indices[i]].recovery]
        survived = [i for i in rps if cap[i].recovery]
        check("recovery-point-sei", SHAPE, len(survived) == len(rps), f"{len(survived)}/{len(rps)} kept the SEI")

        late = [i for i in range(len(cap)) if tslib.delta(cap[i].dts, cap[i].pts) > 0]
        worst = max((tslib.delta(cap[i].dts, cap[i].pts) for i in late), default=0)
        check(
            "dts-before-pts",
            SHAPE,
            not late,
            f"{len(late)}/{len(cap)} AU(s) decode after they present, worst by {worst / 90:.1f} ms",
        )

    print("### open-GOP report")
    failed = 0
    for name, severity, ok, detail in results:
        gating = severity == HARD or args.strict
        status = "PASS" if ok else ("FAIL" if gating else "WARN")
        failed += not ok and gating
        print(f"  {status}  {name:<24} [{severity}]  {detail}")
    print(f"{failed} check(s) failed" if failed else "open-gop: PASS")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
