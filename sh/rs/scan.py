#!/usr/bin/env python3
"""Run the spawn and interval ratchets in one Rust source tree walk."""

import argparse
import sys
from pathlib import Path

from interval import ALLOW as INTERVAL_ALLOW
from interval import HEADER as INTERVAL_HEADER
from interval import calls as interval_calls
from spawn import (
    ALLOW as SPAWN_ALLOW,
)
from spawn import (
    HEADER as SPAWN_HEADER,
)
from spawn import (
    JOIN_SET,
    SPAWN,
    library_files,
    ratchet,
)


def counts(root: Path) -> tuple[dict[str, int], dict[str, int]]:
    spawns: dict[str, int] = {}
    intervals: dict[str, int] = {}
    for rel, text in library_files(root, None):
        found = {match.end() for match in SPAWN.finditer(text)}
        if "JoinSet" in text:
            found |= {match.end() for match in JOIN_SET.finditer(text)}
        if found:
            spawns[rel.as_posix()] = len(found)
        if count := interval_calls(text):
            intervals[rel.as_posix()] = count
    return spawns, intervals


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()
    root = args.root
    spawns, intervals = counts(root)
    status = ratchet(
        "spawn",
        SPAWN_ALLOW,
        SPAWN_HEADER,
        lambda _: spawns,
        "raw tokio spawns",
        "run the work as a `kio::Tasks` child its owner polls, or spawn at a binary's edge",
        current=spawns,
        root=root,
        write=args.write,
    )
    status |= ratchet(
        "interval",
        INTERVAL_ALLOW,
        INTERVAL_HEADER,
        lambda _: intervals,
        "interval timers",
        "learn of the change through MoQ (a track, announcement, or session verdict), and ask before polling",
        current=intervals,
        root=root,
        write=args.write,
    )
    return status


if __name__ == "__main__":
    sys.exit(main())
