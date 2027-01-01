#!/usr/bin/env python3
"""Hold the raw tokio spawns in library code to the reviewed list in sh/rs/spawn.allow.

Libraries run their work as `kio::Tasks` children that an owner polls; only binaries and the
bindings' runtime spawn root tasks. A detached `tokio::spawn`, `spawn_local`, or
`spawn_blocking` in a library outlives whatever started it, so each file that keeps one is
listed with its count and the reason it stays. A file spawning more than its count fails, so
does one spawning fewer, and so does an entry without a reason.

Library code is the `src/` of every crate with a `src/lib.rs`, except `main.rs` and `bin/`,
leaving out test code: `test.rs`, `tests.rs`, `test/`, and `tests/` files, and any item gated
on `cfg(test)` or `cfg(all(test, ...))`, whether a module in its own file or an inline module,
impl, function, or statement. A method named `spawn` is too common to match on its own without
types, so method calls count by receiver: a runtime handle whose name ends in `handle`,
`runtime`, or `pool` in any case (`self.handle.spawn(..)`, `RUNTIME.spawn(..)`), moq-tokio's
spawn helpers, and any named receiver in a file that uses a `JoinSet` (`tasks.spawn(..)`).

Run from `just rs check`; `--write` rewrites the counts, keeping each listed file's reason.
"""

import argparse
import re
import sys
from collections.abc import Callable
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parents[2]
ALLOW = Path("sh/rs/spawn.allow")

# `tokio::spawn(`, `tokio::task::spawn_blocking(`, or one imported from `tokio::task`
# (`task::spawn(`, `spawn_blocking(`, `spawn_local(`), not a method call; a method call on a
# runtime handle (`handle.spawn(`, `self.handle.spawn(`, `RUNTIME.spawn(`, `pool.spawn(`,
# `runtime().spawn(`); or moq-tokio's own helpers (`Spawner::current().spawn(`,
# `runtime::spawn(`, `Detached::spawn(`). Every alternative names `spawn`, which the file filter
# in `library_files` relies on.
METHOD = r"spawn(?:_blocking|_local)?(?:_on)?"
SPAWN = re.compile(
    r"(?<![\w.])(?:tokio::(?:task::)?spawn(?:_blocking|_local)?|task::spawn(?:_blocking|_local)?|spawn_blocking|spawn_local)\s*\("
    rf"|\b\w*(?i:handle|runtime|pool)(?:\(\))?\s*\.\s*{METHOD}\s*\("
    r"|\bSpawner::current\(\)\s*\.\s*spawn\s*\(|\b(?:runtime|Detached)::spawn\s*\("
)
# In a file using a `JoinSet`, any spawn on a named receiver (`tasks.spawn(`, `self.runs.spawn_on(`):
# a set's children are still tokio tasks that tokio, not their owner, polls.
JOIN_SET = re.compile(rf"\b\w+\s*\.\s*{METHOD}\s*\(")
# An item compiled only for tests: `#[cfg(test)]` or `#[cfg(all(test, ...))]`, not `any(test, ...)`,
# then any further attributes.
TEST_GATE = r"#\[cfg\((?:test|all\(\s*test\b[^\]]*\))\)\](?:\s*#\[[^\]]*\])*\s*"
TEST_MOD_FILE = re.compile(TEST_GATE + r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
TEST_ITEM = re.compile(TEST_GATE)
# A declaration, which ends at its `;` or body, unlike a field, match arm, or argument, which a
# `,` also ends.
ITEM = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|const|unsafe|extern)\s+)*"
    r"(?:fn|impl|mod|struct|enum|trait|union|const|static|type|use|macro_rules!)\W"
)
TEST_DIRS = {"test", "tests"}
OPEN, CLOSE = "([{", ")]}"


# A comment, a raw or plain string, or a char literal: everything `code` blanks. A lifetime
# (`'a`) has no closing quote one character on, so it stays.
LITERAL = re.compile(
    r"//[^\n]*|/\*.*?\*/|\bb?r(#*)\".*?\"\1|\"(?:\\.|[^\"\\])*\"|'(?:\\[^']*|[^'\\])'",
    re.S,
)


def code(text: str) -> str:
    """`text` with comments, strings, and chars blanked, keeping lines and braces in code."""
    return LITERAL.sub(lambda found: re.sub(r"[^\n]", " ", found.group()), text)


def item_end(text: str, start: int) -> int:
    """Where the item or statement starting at `start` ends: past its closing `;`, outermost
    `}`, or (outside a declaration) `,`, or before a bracket closing one it sits in."""
    ends = ";" if ITEM.match(text, start) else ";,"
    depth = 0
    for j in range(start, len(text)):
        char = text[j]
        if char in OPEN:
            depth += 1
        elif char in CLOSE:
            depth -= 1
            if depth < 0:
                return j
            if depth == 0 and char == "}":
                return j + 1
        elif char in ends and depth == 0:
            return j + 1
    return len(text)


def strip_inline_tests(text: str) -> str:
    """`text` (already passed through `code`) without its test-only items: an inline module,
    impl, function, or statement gated on `cfg(test)`."""
    out = []
    pos = 0
    for found in TEST_ITEM.finditer(text):
        if found.start() < pos:
            continue
        end = item_end(text, found.end())
        out.append(text[pos : found.start()])
        out.append(re.sub(r"[^\n]", " ", text[found.start() : end]))
        pos = end
    out.append(text[pos:])
    return "".join(out)


def library_files(root: Path, word: str | None):
    """Each library source under rs/ naming `word`, relative to `root`, with its code."""
    for rel, text in non_test_files(root, word):
        if is_library(root, rel):
            yield rel, text


def is_library(root: Path, rel: Path) -> bool:
    src = next(
        parent for parent in rel.parents if parent.name == "src" and (root / parent.parent / "Cargo.toml").is_file()
    )
    path = rel.relative_to(src)
    return path != Path("main.rs") and path.parts[0] != "bin" and (root / src / "lib.rs").is_file()


def non_test_files(root: Path, word: str | None):
    """Each non-test Rust source under a crate's ``src/`` tree, including binaries."""
    for src in sorted(root.glob("rs/**/src")):
        if "target" in src.relative_to(root).parts or not (src.parent / "Cargo.toml").is_file():
            continue
        skipped: set[Path] = set()
        files = sorted(src.rglob("*.rs"))
        texts = {}
        for path in files:
            raw = path.read_text(errors="replace")
            if word is not None and word not in raw and "cfg(" not in raw:
                texts[path] = ""
                continue
            stripped = code(raw)
            texts[path] = strip_inline_tests(stripped) if "cfg(" in raw else stripped
            # Only crate roots and mod.rs load child modules from their own directory.
            base = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") else path.with_suffix("")
            for name in TEST_MOD_FILE.findall(stripped):
                skipped.update({base / f"{name}.rs", base / name})
        for path in files:
            if not texts[path] or "target" in path.relative_to(src).parts:
                continue
            rel = path.relative_to(src)
            if path.name in ("test.rs", "tests.rs") or TEST_DIRS & set(rel.parts[:-1]):
                continue
            if skipped.intersection((path, *path.parents)):
                continue
            yield path.relative_to(root), texts[path]


def counts(root: Path) -> dict[str, int]:
    found = {}
    for rel, text in library_files(root, "spawn"):
        ends = {found.end() for found in SPAWN.finditer(text)}
        if "JoinSet" in text:
            ends |= {found.end() for found in JOIN_SET.finditer(text)}
        if n := len(ends):
            found[rel.as_posix()] = n
    return found


class Entry(NamedTuple):
    count: int
    reason: str


def read_allow(path: Path) -> dict[str, Entry]:
    """Each listed file's `<path> <count> <reason>` line."""
    allowed = {}
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        file, count, *reason = line.split(maxsplit=2)
        if file in allowed:
            raise SystemExit(f"{path}:{number}: {file} is listed twice")
        allowed[file] = Entry(int(count), reason[0] if reason else "")
    return allowed


HEADER = """\
# Raw tokio spawns left in library code: `<file> <count> <why it stays>`, which sh/rs/spawn.py
# holds to these counts. Libraries run work as `kio::Tasks` children an owner polls; a spawn
# stays only at a binding or runtime boundary, where nothing polls it without a public API
# change, for blocking work, or as an exception its own row justifies and a reviewer accepts.
# Convert one and lower its count.
# `python3 sh/rs/spawn.py --write` rewrites the counts, keeping reasons.
"""


def ratchet(
    doc: str,
    allow: Path,
    header: str,
    found: Callable[[Path], dict[str, int]],
    noun: str,
    fix: str,
    current: dict[str, int] | None = None,
    root: Path | None = None,
    write: bool | None = None,
) -> int:
    """The command line of a lint holding each file's `noun` count, from `found`, to the list at `allow`."""
    parser = argparse.ArgumentParser(description=doc, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--write", action="store_true", help="rewrite the list to the current counts")
    args = parser.parse_args()
    selected_root = args.root if root is None else root
    should_write = args.write if write is None else write
    current = found(selected_root) if current is None else current
    allowed = read_allow(selected_root / allow)
    if should_write:
        reasons = {file: entry.reason for file, entry in allowed.items()}
        lines = (f"{file} {n} {reasons.get(file, '')}".rstrip() for file, n in sorted(current.items()))
        (selected_root / allow).write_text(header + "".join(f"{line}\n" for line in lines))
        return 0
    errors = []
    for file in sorted(current.keys() | allowed.keys()):
        have, listed = current.get(file, 0), allowed.get(file, Entry(0, "")).count
        if have and not allowed.get(file, Entry(0, "x")).reason:
            errors.append(f"{file}: listed without a reason it keeps its {noun} in {allow}")
        if have > listed:
            errors.append(f"{file}: {have} {noun}, {listed} allowed: {fix}")
        elif have < listed:
            errors.append(f"{file}: {have} {noun}, {listed} listed: lower its count in {allow}")
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(
        ratchet(
            __doc__,
            ALLOW,
            HEADER,
            counts,
            "raw tokio spawns",
            "run the work as a `kio::Tasks` child its owner polls, or spawn at a binary's edge",
        )
    )
