"""Catch platform-dependent byte casts without building optional plugins for ARM.

This syntax check covers explicit types and known FFI fields. Nightly ARM
Clippy remains the backstop for types inferred across function calls.
"""

import re
import sys
from pathlib import Path

from spawn import code

CRATES = {"libmoq", "moq-ffi", "moq-audio", "moq-video"}
# Match a typed scalar, pointer, slice, or VST3 class ID and its element casts.
BINDING = re.compile(r"\b(\w+)\s*:\s*(?:[&*\[\s]|(?:mut|const)\s+)*(?:\w+::)*(?:c_char|char8|TUID)\b")
CAST = re.compile(r"\b(\w+)\s*(?:\[[^\]]+\])?\s+as\s+([ui]8)\b")


def violations(source: str):
    """Track local bindings and iterator elements within each function."""
    for function in re.finditer(
        r"\bfn\s+.*?(?=\bfn\s+|^\s*(?:pub\s+)?(?:struct|enum|impl)\s+|\Z)", code(source), re.S | re.M
    ):
        body = function.group()
        names = set(BINDING.findall(body))
        # The bindings declare these arrays outside the workspace.
        if "PClassInfo" in body:
            names.update(("cid", "name", "category"))
        if re.search(r"\b(?:CUuuid|(?:get_)?uuid\s*\()", body):
            names.add("bytes")
        if not names:
            continue
        for local in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*[&*]?(?:\w+\.)*(\w+)(?:\[[^\]]+\])?\s*;", body):
            if local[2] in names:
                names.add(local[1])
        # Follow only adapters that preserve the element type before map.
        for chain in re.finditer(
            r"\b(\w+)\s*(?:\.\s*(?:iter|into_iter|copied|cloned|take_while|filter)\s*\([^;)]*\)\s*)*"
            r"\.\s*map\s*\(\s*\|\s*&*\s*(\w+)\s*\|",
            body,
        ):
            if chain[1] in names:
                names.add(chain[2])
        for loop in re.finditer(r"\bfor\s+&*\s*(\w+)\s+in\s+&?\s*(\w+)\b", body):
            if loop[2] in names:
                names.add(loop[1])
        for cast in CAST.finditer(body):
            if cast[1] in names:
                yield source.count("\n", 0, function.start() + cast.start()) + 1, cast[2]


def main(args: list[str]) -> int:
    # select.sh passes Cargo path IDs, whose final directory is the crate name.
    selected = {Path(arg.split("#")[0]).name for arg in args}
    crates = CRATES if not args or "--workspace" in args else CRATES & selected
    failed = False
    for crate in sorted(crates):
        for path in sorted(Path("rs", crate).rglob("*.rs")):
            source = path.read_text()
            if not re.search(r"\bas\s+[ui]8\b", source):
                continue
            for line, target in violations(source):
                hint = "c.to_ne_bytes()[0]" if target == "u8" else "i8::from_ne_bytes(c.to_ne_bytes())"
                print(
                    f"{path}:{line}: c_char as {target} depends on the target; use {hint}",
                    file=sys.stderr,
                )
                failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
