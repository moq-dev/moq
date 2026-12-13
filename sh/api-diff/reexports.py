"""Hold items a crate moved to another crate, and re-exports at their old paths, to the semver rules.

Usage:
  python3 sh/api-diff/reexports.py sources CURRENT_RUSTDOC_JSON SEMVER_CHECKS_LOG
  python3 sh/api-diff/reexports.py view CURRENT_RUSTDOC_JSON SOURCE_RUSTDOC_JSON
  python3 sh/api-diff/reexports.py verify CURRENT_RUSTDOC_JSON SOURCE_RUSTDOC_JSON VIEW_SEMVER_CHECKS_LOG

cargo-semver-checks reads one crate's rustdoc JSON, where `pub use other::Item` points at an
item it cannot see, so an item moved to another crate and re-exported at its old path reads
as removed. sh/api-diff/run.sh settles such a crate in two steps:

- `sources` prints the library name of each crate the moved items come from, one per line.
  It exits 1, naming why, unless the log fails only item-level `*_missing` lints and each
  item it names is importable at that exact path through a non-glob re-export of another
  crate's item of the same kind, or under a re-exported module of another crate. A lint
  naming only the item, as the const one does, matches a re-export of that kind and name;
  `verify` then holds it to its path. A log naming no item also fails, so a change in its
  format can't pass a removal.
- `view` prints the source crate's rustdoc JSON with a new root, named after the current
  crate, that re-exports each item the current crate re-exports from it at the same path,
  and nothing else. cargo-semver-checks between the baseline and that view compares each
  moved item with its released definition: fields, variants, methods, and impls. `verify`
  exits 0 when that log fails nothing on a moved item: no lint other than an item-level
  `*_missing` one, and none of those on an item `view` re-exports. The view lacks every
  item still defined in the current crate, whose failures the first run already settled.
"""

import copy
import json
import re
import sys
from typing import NamedTuple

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
FAILURE = re.compile(r"^--- failure (\S+): ")
LOCATION = re.compile(r"(, previously)? in file .*$")


class Reexport(NamedTuple):
    kind: str
    target: int
    source: str


def reexports(doc):
    """Each path the crate re-exports another crate's item at, as a `Reexport`."""
    index, paths, crates = doc["index"], doc["paths"], doc["external_crates"]
    found = {}

    def visit(module, prefix, seen):
        for child in index[str(module)]["inner"]["module"]["items"]:
            item = index.get(str(child))
            if item is None:
                continue
            inner = item["inner"]
            if "module" in inner:
                # A private module is importable only through a re-export, which reaches it below.
                if item["visibility"] == "public" and child not in seen:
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
                source = crates[str(summary["crate_id"])]["name"]
                found[f"{prefix}::{use['name']}"] = Reexport(summary["kind"], target, source)

    root = doc["root"]
    visit(root, index[str(root)]["name"], frozenset({root}))
    return found


def missing(log):
    """Each `(lint, path)` the log fails, with `None` for the path of a lint no move fires."""
    lint, listing = None, False
    for line in log.splitlines():
        if line.startswith("--- "):
            # A warning's items fail nothing, so they are charged to no lint.
            match = FAILURE.match(line)
            lint, listing = (match.group(1) if match else None), False
            if lint is not None and lint not in KINDS:
                yield lint, None
        elif line == "Failed in:":
            listing = lint in KINDS
        elif listing and line.startswith("  "):
            # `  <kind> <path>, previously in file <file>:<line>`
            yield lint, LOCATION.sub("", line).split()[-1]
        else:
            listing = False


def covering(found, lint, path):
    """The re-exports that cover the item `lint` reports missing at `path`."""
    segments = path.split("::")
    if len(segments) == 1:
        # Some lints, such as the const one, name only the item.
        return [r for other, r in found.items() if r.kind == KINDS[lint] and other.rsplit("::", 1)[-1] == path]
    exact = found.get(path)
    if exact is not None and exact.kind == KINDS[lint]:
        return [exact]
    modules = ("::".join(segments[:i]) for i in range(1, len(segments)))
    return [found[m] for m in modules if m in found and found[m].kind == "module"]


def sources(doc, log):
    """The crates the log's missing items moved to, and why some did not, if any did not."""
    found = reexports(doc)
    out, problems, items = set(), [], 0
    for lint, path in missing(log):
        if path is None:
            problems.append(f"{lint} is not an item-level lint a move fires")
            continue
        items += 1
        covers = covering(found, lint, path)
        if not covers:
            problems.append(f"{lint} {path} is not re-exported from another crate at that path")
        out.update(r.source for r in covers)
    if not items:
        problems.append("the log names no missing item")
    return sorted(out), problems


def view(doc, source):
    """`source`'s rustdoc JSON, with a root named after `doc`'s crate re-exporting what it does from `source`."""
    name = source["index"][str(source["root"])]["name"]
    # Each local item of `source` by its definition path, which `doc` names its foreign items by.
    local = {tuple(p["path"]): int(id) for id, p in source["paths"].items() if p["crate_id"] == 0}
    out = copy.deepcopy(source)
    index = out["index"]
    template = index[str(out["root"])]
    next_id = max(int(id) for id in [*index, *out["paths"]]) + 1

    def add(item_name, inner):
        nonlocal next_id
        item = dict(template, id=next_id, name=item_name, docs=None, links={}, attrs=[], inner=inner)
        index[str(next_id)] = item
        next_id += 1
        return item

    def module(item_name, is_crate):
        return add(item_name, {"module": {"is_crate": is_crate, "items": [], "is_stripped": False}})

    crate = doc["index"][str(doc["root"])]["name"]
    root = module(crate, True)
    modules = {(): root}
    for path, reexport in sorted(reexports(doc).items()):
        if reexport.source != name:
            continue
        definition = tuple(doc["paths"][str(reexport.target)]["path"])
        target = local.get(definition)
        if target is None or str(target) not in index:
            raise LookupError(f"{'::'.join(definition)}, re-exported at {path}, is not in {name}'s documentation")
        *parents, leaf = path.split("::")[1:]
        for i in range(len(parents)):
            key = tuple(parents[: i + 1])
            if key not in modules:
                modules[key] = module(parents[i], False)
                modules[key[:-1]]["inner"]["module"]["items"].append(modules[key]["id"])
        use = {"source": "::".join(definition), "name": leaf, "id": target, "is_glob": False}
        modules[tuple(parents)]["inner"]["module"]["items"].append(add(None, {"use": use})["id"])
    out["root"] = root["id"]
    return out


def verify(doc, source, log):
    """Why the view's log fails a moved item, or nothing when it fails none."""
    name = source["index"][str(source["root"])]["name"]
    found = {path: r for path, r in reexports(doc).items() if r.source == name}
    problems = []
    for lint, path in missing(log):
        if path is None:
            problems.append(f"{lint} fails on an item moved to {name}")
        elif covering(found, lint, path):
            problems.append(f"{lint} {path} is missing from {name} where it is re-exported")
    return problems


def main():
    usage = __doc__.split("\n\n")[1]
    command, *args = sys.argv[1:] or [None]
    if (command, len(args)) not in {("sources", 2), ("view", 2), ("verify", 3)}:
        sys.exit(usage)
    files = []
    for i, arg in enumerate(args):
        with open(arg) as f:
            # Each command's last argument is a log, other than `view`'s.
            files.append(f.read() if command != "view" and i == len(args) - 1 else json.load(f))
    if command == "view":
        try:
            json.dump(view(*files), sys.stdout)
        except LookupError as err:
            sys.exit(f"api-diff: {err}")
        return
    if command == "sources":
        found, problems = sources(*files)
    else:
        found, problems = [], verify(*files)
    for problem in problems:
        print(f"api-diff: {problem}", file=sys.stderr)
    if problems:
        sys.exit(1)
    for crate in found:
        print(crate)


if __name__ == "__main__":
    main()
