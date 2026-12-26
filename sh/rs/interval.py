#!/usr/bin/env python3
"""Hold the interval timers in library code to the reviewed list in sh/rs/interval.allow.

Libraries learn of state changes through MoQ (a track, an announcement, a session verdict), not
by polling on a timer, so each file that calls `interval` or `interval_at` from `kio::clock` or
`tokio::time` is listed with its count and the reason it stays. A file with more than its count
fails, so does one with fewer, and so does an entry without a reason.

Library code is what sh/rs/spawn.py says it is: no binaries and no test code. A call counts by
its path (`kio::clock::interval(..)`, `time::interval_at(..)`) or by what the file imports,
renames and globs included; a method (`.interval()`) does not. A `sleep` in a loop polls too,
but one-shot and retry sleeps look the same, so review catches those.

Run from `just rs check`; `--write` rewrites the counts, keeping each listed file's reason.
"""

import re
import sys
from pathlib import Path

from spawn import library_files, ratchet

ALLOW = Path("sh/rs/interval.allow")
TIMERS = {"interval", "interval_at"}
MODULES = {"clock", "time"}
USE = re.compile(r"\buse\s+([^;]+);")
# One entry of a use tree: its path, then a `{...}` group or a rename.
ENTRY = re.compile(r"\s*([\w:*\s]*?)\s*(?:\{(.*)\}|\bas\s+(\w+))?\s*", re.S)


def imports(tree: str, prefix: tuple[str, ...] = ()):
    """Each path a use tree imports, as its segments, with the name it binds."""
    depth = start = 0
    for at, char in enumerate(tree + ","):
        depth += (char == "{") - (char == "}")
        if char != "," or depth:
            continue
        entry = ENTRY.fullmatch(tree[start:at])
        start = at + 1
        if not entry:
            continue
        path = prefix + tuple(re.findall(r"\w+|\*", entry[1]))
        if entry[2] is not None:
            yield from imports(entry[2], path)
            continue
        if path[-1:] == ("self",):
            path = path[:-1]
        if path:
            yield path, entry[3] or path[-1]


def calls(text: str) -> int:
    """How many interval timers `text` (code without its tests) creates."""
    modules, functions = set(MODULES), set()
    for tree in USE.findall(text):
        for path, name in imports(tree):
            if path[-1] in MODULES:
                modules.add(name)
            elif path[-2:-1] and path[-2] in MODULES:
                if path[-1] == "*":
                    functions |= TIMERS
                elif path[-1] in TIMERS:
                    functions.add(name)
    pattern = rf"\b(?:{'|'.join(sorted(modules))})\s*::\s*(?:interval|interval_at)\s*\("
    if functions:
        pattern += rf"|(?<![\w.:])(?<!fn )(?:{'|'.join(sorted(functions))})\s*\("
    return len(re.findall(pattern, text))


def counts(root: Path) -> dict[str, int]:
    return {rel.as_posix(): n for rel, text in library_files(root, "interval") if (n := calls(text))}


HEADER = """\
# Interval timers left in library code: `<file> <count> <why it stays>`, which
# sh/rs/interval.py holds to these counts. Libraries learn of state changes through MoQ, not by
# polling; a timer stays only for work that is periodic by nature, or as an exception its own
# row justifies and a reviewer accepts. Remove one and lower its count.
# `python3 sh/rs/interval.py --write` rewrites the counts, keeping reasons.
"""


if __name__ == "__main__":
    sys.exit(
        ratchet(
            __doc__,
            ALLOW,
            HEADER,
            counts,
            "interval timers",
            "learn of the change through MoQ (a track, announcement, or session verdict), and ask before polling",
        )
    )
