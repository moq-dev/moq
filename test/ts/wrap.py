#!/usr/bin/env python3
"""Move a transport stream's clock so its 33-bit PCR, PTS and DTS wrap partway through.

    ./wrap.py in.ts out.ts --at 10

Every PCR, OPCR, PTS and DTS moves by one offset, chosen so the first PCR lands `--at` seconds
before the wrap (about 26.5 h). Nothing else changes, so the clip plays as it did, its clock
crossing zero at that point, as a broadcast does once a day.
"""

import argparse
import sys

import tslib


def shift(data, at):
    """`data` with every clock field moved so the first PCR sits `at` seconds before the wrap."""
    out = bytearray(data)
    first = next((ticks for pkt in tslib.packets(data) if (ticks := tslib.pcr(pkt)) is not None), None)
    if first is None:
        raise ValueError("the stream carries no PCR")
    offset = tslib.PCR_WRAP - round(at * 27_000_000) - first
    # Whole 90 kHz ticks, so the PTS and DTS move by exactly what the PCR does.
    offset -= offset % 300
    stamps = offset // 300
    moved = 0
    for at_packet in range(0, len(out), tslib.SIZE):
        pkt = out[at_packet : at_packet + tslib.SIZE]
        field = tslib.adaptation(pkt)
        if field:
            # PCR then OPCR follow the flags byte, each six bytes, when flagged.
            at_clock = at_packet + 6
            for flag in (0x10, 0x08):
                if field[0] & flag:
                    clock = bytes(out[at_clock : at_clock + 6])
                    base = int.from_bytes(clock[:5], "big") >> 7
                    ticks = base * 300 + ((clock[4] & 1) << 8 | clock[5])
                    out[at_clock : at_clock + 6] = tslib.pcr_field(ticks + offset)
                    at_clock += 6
        start = tslib.payload_offset(pkt)
        if start is None or not tslib.pusi(pkt) or pkt[start : start + 3] != b"\0\0\1":
            continue
        times = tslib.pes_times(pkt)
        flags = pkt[start + 7] >> 6
        if times is None or (flags & 2 and times[0] is None) or (flags == 3 and times[1] is None):
            raise ValueError(f"packet {at_packet // tslib.SIZE} splits a PES header's timestamps")
        for value, place, prefix in ((times[0], 9, flags), (times[1], 14, 1)):
            if value is not None:
                at_field = at_packet + start + place
                out[at_field : at_field + 5] = tslib.timestamp_field(prefix, value + stamps)
                moved += 1
    if not moved:
        raise ValueError("the stream carries no PES timestamps")
    return bytes(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("source")
    parser.add_argument("output")
    parser.add_argument("--at", type=float, required=True, help="seconds into the clip the clock wraps")
    args = parser.parse_args()
    with open(args.source, "rb") as f:
        data = f.read()
    try:
        moved = shift(data, args.at)
    except ValueError as err:
        sys.exit(f"wrap.py: {args.source}: {err}")
    with open(args.output, "wb") as f:
        f.write(moved)


if __name__ == "__main__":
    main()
