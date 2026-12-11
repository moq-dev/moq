#!/usr/bin/env python3
"""Fail when a `verify-*` skill's Coverage table names code that no longer exists.

Each row's Code cell is a repo-relative Rust or TypeScript path, then the symbols it covers,
each in backticks; another path starts that file's symbols. Parenthesized notes
are prose and go unchecked. A symbol `A::b` must define `A` and `b` in its file:
an item (`fn`, `struct`, `enum`, ...), a field, or a variant, and `b` must sit
inside `A`'s own definition or `impl` blocks, so a same-named member of another
type does not count. Lowercase leading segments name modules and are skipped.
TypeScript names top-level declarations and direct class or object members as `A.b`.
A rename or deletion of modelled code fails here until the table, and so the
model's mapping, follows it. Each skill's `paths:` frontmatter, which scopes when
Claude Code offers it, must match every path its table names, so new coverage
cannot fall outside the trigger.

`--root DIR` checks another tree. TypeScript rows use the Bun workspace parser.
"""

import argparse
import json
import re
import subprocess
import sys
from functools import cache
from pathlib import Path

TICKED = re.compile(r"`([^`]+)`")
PAREN = re.compile(r"\([^()]*\)")
ITEM = r"\b(?:fn|struct|enum|trait|type|mod|const|static|union)\s+{}\b"
# Where a type's members live: its definition, and each `impl` whose header `implements` names it.
DEFINITION = r"\b(?:struct|enum|union|trait)\s+{}\b[^;{{]*\{{"
IMPL = re.compile(r"\bimpl\b([^;{]*)\{")
# A field `name: T`, or a variant `Name,`, `Name(..)`, `Name {{`, or `Name` alone; a call such as `name(..)` is neither.
FIELD = r"^\s*(?:pub(?:\([^)]*\))?\s+)?{}\s*:(?!:)"
VARIANT = r"^\s*{}\s*(?:,|\(|\{{|$)"
SCOPE = re.compile(r'^  - "([^"]+)"$')


def rows(skill: Path):
    """Yield (line number, Code cell) for each body row of the Coverage table."""
    inside = False
    for number, line in enumerate(skill.read_text().splitlines(), 1):
        if line.startswith("## "):
            inside = line.strip() == "## Coverage"
            continue
        if not inside or not line.startswith("|"):
            continue
        cell = line.split("|")[1].strip()
        if cell == "Code" or set(cell) <= set("-: "):
            continue
        yield number, cell


def scope(skill: Path) -> list[str] | None:
    """The `paths:` globs in a skill's frontmatter, or None when it declares none."""
    lines = skill.read_text().splitlines()
    if not lines or lines[0] != "---" or "paths:" not in lines[1 : lines.index("---", 1)]:
        return None
    start = lines.index("paths:") + 1
    globs = []
    for line in lines[start:]:
        match = SCOPE.match(line)
        if not match:
            break
        globs.append(match.group(1))
    return globs


def glob(pattern: str) -> re.Pattern:
    """Compile a path glob where `**` spans directories and `*` stays within one."""
    parts = re.split(r"(\*\*/?|\*|\?)", pattern)
    wild = {"**/": "(?:.*/)?", "**": ".*", "*": "[^/]*", "?": "[^/]"}
    return re.compile("".join(wild.get(part, re.escape(part)) for part in parts) + r"\Z")


def defines(source: str, name: str) -> bool:
    escaped = re.escape(name)
    member = VARIANT if name[:1].isupper() else FIELD
    return bool(re.search(ITEM.format(escaped), source) or re.search(member.format(escaped), source, re.MULTILINE))


def implements(header: str) -> str:
    """The last segment of the type an `impl` header implements, ignoring generics, bounds, and `where`."""
    flat, depth, prev = "", 0, ""
    for char in header:
        if not (char == ">" and prev == "-"):
            depth += {"<": 1, ">": -1}.get(char, 0)
        prev = char
        if depth == 0 and char != ">":
            flat += char
    flat = re.split(r"\bwhere\b", flat)[0]
    flat = re.split(r"\bfor\b", flat)[-1]
    path = re.findall(r"[A-Za-z_][\w:]*", flat)
    return path[0].split("::")[-1] if path else ""


def bodies(source: str, owner: str) -> str:
    """Join the brace-matched bodies of `owner`'s definition and `impl` blocks."""
    spans = []
    impls = (m for m in IMPL.finditer(source) if implements(m.group(1)) == owner)
    for match in sorted([*re.finditer(DEFINITION.format(re.escape(owner)), source), *impls], key=lambda m: m.start()):
        depth, start = 0, match.end() - 1
        for end in range(start, len(source)):
            depth += {"{": 1, "}": -1}.get(source[end], 0)
            if depth == 0:
                spans.append(source[start + 1 : end])
                break
    return "\n".join(spans)


@cache
def typescript_symbols(path: Path) -> set[str]:
    script = Path(__file__).resolve().parents[1] / "js/common/coverage-symbols.ts"
    return set(json.loads(subprocess.check_output(["bun", script, path])))


def check(root: Path, skills_dir: Path, tables: list[Path]) -> list[str]:
    errors = []
    skills = sorted((root / skills_dir).glob("verify-*/SKILL.md"))
    for skill in [*skills, *(root / table for table in tables)]:
        where = skill.relative_to(root)
        found = False
        globs = scope(skill) if skill in skills else []
        if globs is None or (skill in skills and not globs):
            errors.append(f"{where}: no `paths:` frontmatter scoping the skill to its Coverage code")
            globs = []
        for number, cell in rows(skill):
            found = True
            tokens = TICKED.findall(PAREN.sub("", cell))
            source = None
            for token in tokens:
                if "/" in token or token.endswith((".ts", ".rs")):
                    path = root / token
                    if skill in skills and not any(glob(g).match(token) for g in globs):
                        errors.append(f"{where}:{number}: `{token}` is outside the skill's `paths:` scope")
                    if path.suffix not in {".rs", ".ts"} or not path.is_file():
                        errors.append(f"{where}:{number}: `{token}` is not a Rust or TypeScript file in the tree")
                        source = False
                    elif path.suffix == ".ts":
                        source = typescript_symbols(path)
                    else:
                        source = path.read_text()
                    continue
                if source is None:
                    errors.append(f"{where}:{number}: the Code cell must start with a repo-relative path")
                    break
                if source is False:
                    continue
                if isinstance(source, set):
                    if token not in source:
                        errors.append(f"{where}:{number}: `{token}` is not defined in {path.relative_to(root)}")
                    continue
                segments = token.split("::")
                for index, segment in enumerate(segments):
                    if index < len(segments) - 1 and not segment[:1].isupper():
                        continue
                    owner = segments[index - 1] if index and segments[index - 1][:1].isupper() else None
                    if not defines(bodies(source, owner) if owner else source, segment):
                        place = f"`{owner}`" if owner else "file"
                        errors.append(f"{where}:{number}: `{token}`: no `{segment}` defined in its {place}")
            if not tokens:
                errors.append(f"{where}:{number}: the Code cell names no code")
        if not found:
            errors.append(f"{where}: no Coverage table")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument(
        "--skills-dir", type=Path, default=Path(".claude/skills"), help="skills directory relative to root"
    )
    parser.add_argument("tables", nargs="*", type=Path, help="additional Coverage documents relative to root")
    args = parser.parse_args()
    errors = check(args.root, args.skills_dir, args.tables)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
