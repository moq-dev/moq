#!/usr/bin/env python3
"""Hold the raw tokio spawns in library code to the reviewed list in sh/rs/spawn.allow.

Libraries run their work as `kio::Tasks` children that an owner polls; only binaries and the
bindings' runtime spawn root tasks (quest/m3/spawn-audit.md). A detached `tokio::spawn`,
`spawn_local`, or `spawn_blocking` in a library outlives whatever started it, so each one left
is listed with its count per file. A file spawning more than its count fails, and so does one
spawning fewer, so the list shrinks as the spawn audit converts them.

Library code is the `src/` of every crate with a `src/lib.rs`, except `main.rs` and `bin/`,
leaving out test modules: `test.rs`, `tests.rs`, `test/`, and `tests/` files, and modules gated
on `cfg(test)` or `cfg(all(test, ...))`, whether in their own file or inline. Calls through a
runtime handle (`handle.spawn(..)`) are not matched: a method named `spawn` is too common to
tell apart without types. Crate-private wrappers that box a future before spawning it count at
their call sites, so routing a spawn through one never hides it.

Run from `just rs check`; `--write` rewrites the list to the current counts.
"""

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ALLOW = Path("sh/rs/spawn.allow")

# `tokio::spawn(`, `tokio::task::spawn_blocking(`, one imported from `tokio::task`
# (`task::spawn(`, `spawn_blocking(`, `spawn_local(`), or a crate's boxing wrapper around them
# (`runtime::spawn(`, `runtime::spawn_on(`, `task::spawn_on(`), not a method call.
SPAWN = re.compile(
    r"(?<![\w.])(?:tokio::(?:task::)?spawn(?:_blocking|_local)?|runtime::spawn(?:_on)?|task::spawn(?:_blocking|_local|_on)?|spawn_blocking|spawn_local)\s*\("
)
# A module compiled only for tests: `#[cfg(test)]` or `#[cfg(all(test, ...))]`, not `any(test, ...)`.
TEST_GATE = r"#\[cfg\((?:test|all\(\s*test\b[^\]]*\))\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+"
TEST_MOD_FILE = re.compile(TEST_GATE + r"(\w+)\s*;")
TEST_MOD_BLOCK = re.compile(TEST_GATE + r"\w+\s*\{")
TEST_DIRS = {"test", "tests"}


# A comment, a raw or plain string, or a char literal: everything `code` blanks. A lifetime
# (`'a`) has no closing quote one character on, so it stays.
LITERAL = re.compile(
    r"//[^\n]*|/\*.*?\*/|\bb?r(#*)\".*?\"\1|\"(?:\\.|[^\"\\])*\"|'(?:\\[^']*|[^'\\])'",
    re.S,
)


def code(text: str) -> str:
    """`text` with comments, strings, and chars blanked, keeping lines and braces in code."""
    return LITERAL.sub(lambda found: re.sub(r"[^\n]", " ", found.group()), text)


def strip_inline_tests(text: str) -> str:
    """`text` (already passed through `code`) without its inline test-only `mod x { ... }` blocks."""
    out = []
    pos = 0
    for found in TEST_MOD_BLOCK.finditer(text):
        if found.start() < pos:
            continue
        out.append(text[pos : found.start()])
        depth, j = 1, found.end()
        while j < len(text) and depth:
            depth += {"{": 1, "}": -1}.get(text[j], 0)
            j += 1
        out.append(re.sub(r"[^\n]", " ", text[found.start() : j]))
        pos = j
    out.append(text[pos:])
    return "".join(out)


def library_files(root: Path):
    """Each library source under rs/, relative to `root`, with its code."""
    for src in sorted(root.glob("rs/**/src")):
        # A library is a crate with a `src/lib.rs`; a binary-only crate is an edge.
        if not (src.parent / "Cargo.toml").is_file() or not (src / "lib.rs").is_file():
            continue
        skipped: set[Path] = set()
        files = sorted(src.rglob("*.rs"))
        texts = {}
        for path in files:
            raw = path.read_text(errors="replace")
            # Only a file naming a spawn needs its literals and test blocks told apart.
            texts[path] = strip_inline_tests(code(raw)) if "spawn" in raw else ""
            # `mod name;` in `dir/mod.rs`, `lib.rs`, or `main.rs` lives beside it; elsewhere in `dir/file/`.
            base = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") else path.with_suffix("")
            for name in TEST_MOD_FILE.findall(raw):
                skipped.update({base / f"{name}.rs", base / name})
        for path in files:
            if not texts[path]:
                continue
            rel = path.relative_to(src)
            if rel.parts[0] == "bin" or rel == Path("main.rs"):
                continue
            if path.name in ("test.rs", "tests.rs") or TEST_DIRS & set(rel.parts[:-1]):
                continue
            if skipped.intersection((path, *path.parents)):
                continue
            yield path.relative_to(root), texts[path]


def counts(root: Path) -> dict[str, int]:
    found = {}
    for rel, text in library_files(root):
        if n := len(SPAWN.findall(text)):
            found[rel.as_posix()] = n
    return found


def read_allow(path: Path) -> dict[str, int]:
    allowed = {}
    for number, line in enumerate(path.read_text().splitlines(), 1):
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        file, count = line.rsplit(maxsplit=1)
        if file in allowed:
            raise SystemExit(f"{path}:{number}: {file} is listed twice")
        allowed[file] = int(count)
    return allowed


HEADER = """\
# Raw tokio spawns left in library code, per file, which sh/rs/spawn.py holds to these counts.
# Convert one to a `kio::Tasks` child its owner polls and lower its count (quest/m3/spawn-audit.md);
# a new one needs a reason the reviewer accepts. `python3 sh/rs/spawn.py --write` rewrites this.
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--write", action="store_true", help="rewrite the list to the current counts")
    args = parser.parse_args()
    found = counts(args.root)
    allow = args.root / ALLOW
    if args.write:
        allow.write_text(HEADER + "".join(f"{file} {n}\n" for file, n in sorted(found.items())))
        return 0
    allowed = read_allow(allow)
    errors = []
    for file in sorted(found.keys() | allowed.keys()):
        have, listed = found.get(file, 0), allowed.get(file, 0)
        if have > listed:
            errors.append(
                f"{file}: {have} raw tokio spawns, {listed} allowed: run the work as a `kio::Tasks` "
                "child its owner polls, or spawn at a binary's edge"
            )
        elif have < listed:
            errors.append(f"{file}: {have} raw tokio spawns, {listed} listed: lower its count in {ALLOW}")
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
