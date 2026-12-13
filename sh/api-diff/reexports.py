"""Tell whether a crate's cargo-semver-checks failures only name items it re-exports from another crate.

Usage: python3 sh/api-diff/reexports.py CURRENT_RUSTDOC_JSON SEMVER_CHECKS_LOG

cargo-semver-checks reads one crate's rustdoc JSON, where `pub use other::Item` points at an
item it cannot see, so an item moved to another crate and re-exported at its old path reads
as removed. Exits 0 when the log fails only item-level `*_missing` lints and each item it
names is importable at that exact path through a non-glob re-export of another crate's item
of the same kind, or sits under a re-exported module of another crate; a lint naming only
the item, as the const one does, matches a re-export of that kind and name at any path. Exits 1 otherwise,
naming each item that is not, and when the log names no item, so a change in its format
can't pass a removal. A moved item's own shape (fields, methods, impls) is not compared.
"""

import json
import re
import sys

# Each item-level lint a move fires, by the rustdoc kind of the item it names.
KINDS = {
    "struct_missing": "struct",
    "enum_missing": "enum",
    "trait_missing": "trait",
    "function_missing": "function",
    "module_missing": "module",
    "union_missing": "union",
    "pub_module_level_const_missing": "constant",
    "pub_static_missing": "static",
    "declarative_macro_missing": "macro",
}
FAILURE = re.compile(r"^--- failure ([a-z_]+): ")
LOCATION = re.compile(r"(, previously)? in file .*$")


def reexports(doc):
    """Each path the crate re-exports another crate's item at, mapped to that item's kind."""
    index, paths = doc["index"], doc["paths"]
    found = {}

    def visit(module, prefix, seen):
        for child in index[str(module)]["inner"]["module"]["items"]:
            item = index.get(str(child))
            if item is None:
                continue
            inner = item["inner"]
            if "module" in inner:
                if child not in seen:
                    visit(child, f"{prefix}::{item['name']}", seen | {child})
                continue
            use = inner.get("use")
            if use is None or use["id"] is None:
                continue
            target = use["id"]
            # The index holds only this crate's items, private modules included; `paths` lacks those.
            local = index.get(str(target))
            summary = paths.get(str(target))
            if local is not None:
                # A local module re-exported elsewhere carries its own re-exports to the new path.
                if "module" in local["inner"] and target not in seen:
                    visit(target, prefix if use["is_glob"] else f"{prefix}::{use['name']}", seen | {target})
            elif summary is not None and summary["crate_id"] != 0 and not use["is_glob"]:
                # Another crate's glob can't be enumerated here, so it covers nothing.
                found[f"{prefix}::{use['name']}"] = summary["kind"]

    root = doc["root"]
    visit(root, index[str(root)]["name"], frozenset({root}))
    return found


def missing(log):
    """Each `(lint, path)` the log fails, with `None` for the path of a lint no move fires."""
    lint, listing = None, False
    for line in log.splitlines():
        if match := FAILURE.match(line):
            lint, listing = match.group(1), False
            if lint not in KINDS:
                yield lint, None
        elif line == "Failed in:":
            listing = True
        elif listing and line.startswith("  "):
            # `  <kind> <path>, previously in file <file>:<line>`
            yield lint, LOCATION.sub("", line).split()[-1]
        else:
            listing = False


def problems(doc, log):
    """Why the log's failures are not all re-exports, or nothing when they are."""
    found = reexports(doc)
    modules = {path for path, kind in found.items() if kind == "module"}
    out, items = [], 0
    for lint, path in missing(log):
        if path is None:
            out.append(f"{lint} is not an item-level lint a move fires")
            continue
        if lint not in KINDS:
            continue
        items += 1
        segments = path.split("::")
        if len(segments) == 1:
            # Some lints, such as the const one, name only the item, so any re-export of it counts.
            covered = any(kind == KINDS[lint] and other.rsplit("::", 1)[-1] == path for other, kind in found.items())
        else:
            covered = found.get(path) == KINDS[lint] or any(
                "::".join(segments[:i]) in modules for i in range(1, len(segments))
            )
        if not covered:
            out.append(f"{lint} {path} is not re-exported from another crate at that path")
    if not items:
        out.append("the log names no missing item")
    return out


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__.split("\n\n")[1])
    with open(sys.argv[1]) as f:
        doc = json.load(f)
    with open(sys.argv[2]) as f:
        log = f.read()
    found = problems(doc, log)
    for problem in found:
        print(f"api-diff: {problem}", file=sys.stderr)
    sys.exit(1 if found else 0)


if __name__ == "__main__":
    main()
