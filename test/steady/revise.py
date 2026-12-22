#!/usr/bin/env python3
"""Revise a live transport stream's PMT and SDT on a period, as a broadcast's SI changes.

    ffmpeg ... -f mpegts - | revise.py --period 10 | moq ... import ts

Each period of program clock, the next PMT version lists an asynchronous KLV stream the one before
did not, or drops it again, and the next SDT version renames the service. Every other packet
passes through as it came, so the import's per-stream and SI state turns over all run long.
"""

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "ts"))

import tslib

PMT_TABLE, SDT_TABLE = 0x02, 0x42
# An asynchronous KLV stream (SMPTE RP 217) that carries nothing: declaring it is the revision.
KLV = bytes([0x06, 0xE0 | 0x1FF0 >> 8, 0x1FF0 & 0xFF, 0xF0, 6, 0x05, 4]) + b"KLVA"
# The service name ffmpeg is given, its last two digits the revision.
NAME = b"steady00"


def repack(packet, section):
    """`packet` carrying `section` whole in place of the one it held."""
    head = packet[:4]
    if head[3] & 0x20:
        raise ValueError("a PSI packet with an adaptation field")
    body = b"\0" + section
    if len(body) > tslib.SIZE - 4:
        raise ValueError("the revised section outgrows its packet")
    return head + body + b"\xff" * (tslib.SIZE - 4 - len(body))


def revise(packet, epoch):
    """The packet with its PMT or SDT moved to `epoch`'s revision, or as it came."""
    section = tslib.single_section(packet)
    if section is None or section[0] not in (PMT_TABLE, SDT_TABLE):
        return packet
    extension = int.from_bytes(section[3:5], "big")
    body = section[8:-4]
    if section[0] == PMT_TABLE:
        if epoch % 2:
            body += KLV
    else:
        at = body.find(NAME)
        if at < 0:
            raise ValueError(f"the SDT names no {NAME.decode()!r} service")
        body = body[: at + len(NAME) - 2] + b"%02d" % (epoch % 100) + body[at + len(NAME) :]
    return repack(packet, tslib.long_section(section[0], extension, body, version=epoch % 32))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--period", type=float, required=True, help="seconds of program clock per revision")
    args = parser.parse_args()
    source, sink = sys.stdin.buffer, sys.stdout.buffer
    pending = b""
    first = epoch = None
    while chunk := source.read1(1 << 16):
        pending += chunk
        whole = len(pending) - len(pending) % tslib.SIZE
        out = []
        for packet in tslib.packets(pending[:whole]):
            ticks = tslib.pcr(packet)
            if ticks is not None:
                first = ticks if first is None else first
                epoch = int((ticks - first) % tslib.PCR_WRAP / 27_000_000 // args.period)
            # Tables before the first clock pass as they came; the import waits for both anyway.
            out.append(packet if epoch is None else revise(packet, epoch))
        pending = pending[whole:]
        sink.write(b"".join(out))
        sink.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
