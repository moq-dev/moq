"""Catch platform-dependent byte casts without building optional plugins for ARM."""

import re
import sys
from pathlib import Path

from spawn import code

CRATES = {"libmoq", "moq-ffi", "moq-audio", "moq-video"}
# Match a typed scalar, pointer, slice, or VST3 class ID and its element casts.
BINDING = re.compile(r"\b(\w+)\s*:\s*(?:[&*\[\s]|(?:mut|const)\s+)*(?:\w+::)*(?:c_char|TUID)\b")
CAST = re.compile(r"\b(\w+)\s*(?:\[[^\]]+\])?\s*\)*\s*\bas\s+([ui]8)\b")


def violations(source: str):
    """Track local bindings and iterator elements within each function."""
    for function in re.finditer(r"\bfn\s+.*?(?=\bfn\s+|\Z)", code(source), re.S):
        body = function.group()
        names = set(BINDING.findall(body))
        if not names:
            continue
        for chain in re.finditer(r"\b(\w+)\s*\.\s*(?:into_)?iter\s*\(\s*\)([^;]*)", body):
            if chain[1] in names:
                names.update(re.findall(r"\|\s*&*\s*(\w+)\s*\|", chain[2]))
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
            if "c_char" not in source and "TUID" not in source:
                continue
            for line, target in violations(source):
                print(
                    f"{path}:{line}: c_char as {target} depends on the target; use .to_ne_bytes()[0] for raw bytes",
                    file=sys.stderr,
                )
                failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
