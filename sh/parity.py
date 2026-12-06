#!/usr/bin/env python3
"""Check that Rust `moq-auth` `wire::Scope` and JS `@moq/auth` `ScopeSchema` read the same fields.

Run from `just rs lint` and the JS workspace check, so an edit on either side is caught.
It compares Rust field identifiers with JS object keys; a `#[serde(rename)]` on a Scope
field would need this check to read the renamed name instead.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

RUST = "rs/moq-auth/src/wire.rs"
JS = "js/auth/src/claims.ts"

RAW = re.compile(r'b?r(#*)"')
CHAR = re.compile(r"'(\\.[^']*|[^'\\])'")

OPEN = "([{"
CLOSE = ")]}"


def ident(source: str, i: int) -> bool:
    """Whether the character before `i` continues an identifier."""
    return i > 0 and (source[i - 1].isalnum() or source[i - 1] == "_")


def blank(source: str, quotes: str, rust: bool = False) -> str:
    """Spaces over comments and string contents, keeping every offset and newline."""
    out = list(source)

    def space(start: int, end: int) -> None:
        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "

    i = 0
    while i < len(source):
        c = source[i]
        if source.startswith("//", i):
            end = source.find("\n", i)
            end = len(source) if end < 0 else end
            space(i, end)
            i = end
        elif source.startswith("/*", i):
            end = source.find("*/", i + 2)
            if end < 0:
                raise ValueError("unterminated block comment")
            space(i, end + 2)
            i = end + 2
        elif rust and not ident(source, i) and (raw := RAW.match(source, i)):
            end = source.find('"' + raw.group(1), raw.end())
            if end < 0:
                raise ValueError("unterminated raw string literal")
            space(raw.end(), end)
            i = end + 1 + len(raw.group(1))
        elif rust and (char := CHAR.match(source, i)):
            # A char literal; a lone `'` is a lifetime.
            space(i + 1, char.end() - 1)
            i = char.end()
        elif c in quotes:
            j = i + 1
            while j < len(source) and source[j] != c:
                j += 2 if source[j] == "\\" else 1
            if j >= len(source):
                raise ValueError("unterminated string literal")
            space(i + 1, j)
            i = j + 1
        else:
            i += 1
    return "".join(out)


def braced(source: str, start: int) -> tuple[int, int]:
    """The offsets just inside the `{` at `start` and its matching `}`."""
    depth = 0
    for i in range(start, len(source)):
        if source[i] in OPEN:
            depth += 1
        elif source[i] in CLOSE:
            depth -= 1
            if depth == 0:
                return start + 1, i
    raise ValueError("unbalanced braces")


def fields(original: str, blanked: str, span: tuple[int, int], pattern: str, opens: str, closes: str) -> list[str]:
    """The name of each top-level comma-separated entry in `span`, in order."""
    entries: list[str] = []
    depth = 0
    begin = span[0]
    for i in range(span[0], span[1] + 1):
        c = blanked[i] if i < span[1] else ","
        if c in opens:
            depth += 1
        elif c in closes:
            depth -= 1
        elif c == "," and depth == 0:
            entry = blanked[begin:i]
            if entry.strip():
                m = re.match(r"\s*" + pattern, entry, re.S)
                if not m:
                    start = begin + len(entry) - len(entry.lstrip())
                    line = original.count("\n", 0, start) + 1
                    text = original.splitlines()[line - 1].strip()
                    raise ValueError(f"line {line}: unrecognized Scope entry `{text}`")
                entries.append(m.group(1))
            begin = i + 1
    return entries


def rust_fields(source: str) -> list[str]:
    blanked = blank(source, '"', rust=True)
    m = re.search(r"\bstruct\s+Scope\s*\{", blanked)
    if not m:
        raise ValueError("could not locate `struct Scope`")
    # Generic arguments (`HashMap<K, V>`) nest commas too.
    pattern = r"(?:#\[.*?\]\s*)*(?:pub(?:\([^)]*\))?\s+)?([A-Za-z_]\w*)\s*:"
    return fields(source, blanked, braced(blanked, m.end() - 1), pattern, OPEN + "<", CLOSE + ">")


def js_fields(source: str) -> list[str]:
    blanked = blank(source, "\"'`")
    m = re.search(r"\bexport\s+const\s+ScopeSchema\b.*?\bz\.strictObject\(\s*\{", blanked, re.S)
    if not m:
        raise ValueError("could not locate `ScopeSchema`'s `z.strictObject({`")
    return fields(source, blanked, braced(blanked, m.end() - 1), r"([A-Za-z_$][\w$]*)\s*:", OPEN, CLOSE)


def check(root: Path = ROOT) -> list[str]:
    sides = {}
    errors: list[str] = []
    for rel, parse in ((RUST, rust_fields), (JS, js_fields)):
        try:
            sides[rel] = set(parse((root / rel).read_text()))
        except (OSError, ValueError) as err:
            errors.append(f"{rel}: {err}")
    if errors:
        return errors
    if missing := sorted(sides[RUST] - sides[JS]):
        errors.append(f"{JS}: ScopeSchema lacks Rust wire::Scope fields: {', '.join(missing)}")
    if missing := sorted(sides[JS] - sides[RUST]):
        errors.append(f"{RUST}: wire::Scope lacks JS ScopeSchema fields: {', '.join(missing)}")
    return errors


def main() -> int:
    errors = check(Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT)
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
