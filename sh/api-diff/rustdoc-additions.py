"""Print additions to the public paths in rustdoc JSON. Usage: rustdoc-additions.py CURRENT [BASELINE]."""

import difflib
import json
import re
import sys


def hidden(item):
    for attr in item.get("attrs", []):
        text = attr.get("other", "") if isinstance(attr, dict) else attr
        if re.search(r"#\[doc\s*\(\s*hidden\b", text):
            return True
    return False


def inventory(doc):
    """Walk importable paths, including aliases. Definition paths can contain private modules."""
    index = doc["index"]
    found = set()
    names = {}
    trait_impls = set()

    # Only impl headers need types: From<A> and From<B> are distinct API.
    def type_name(ty):
        kind, value = next(iter(ty.items()))
        if kind in ("generic", "primitive", "lifetime"):
            return value
        if kind == "resolved_path":
            return path_name(value)
        if kind == "type":
            return type_name(value)
        if kind == "const":
            return value["expr"]
        if kind == "borrowed_ref":
            return ("&mut " if value["is_mutable"] else "&") + type_name(value["type"])
        if kind == "slice":
            return f"[{type_name(value)}]"
        if kind == "array":
            return f"[{type_name(value['type'])}; {value['len']}]"
        if kind == "tuple":
            return "(" + ", ".join(map(type_name, value)) + (",)" if len(value) == 1 else ")")
        if kind == "dyn_trait":
            return "dyn " + " + ".join(path_name(t["trait"]) for t in value["traits"])
        raise ValueError(f"unsupported rustdoc impl type: {kind}")

    def path_name(ref):
        summary = doc["paths"].get(str(ref["id"]))
        name = names.get(ref["id"]) or ("::".join(summary["path"]) if summary else ref["path"])
        if ref["args"]:
            args = ref["args"]["angle_bracketed"]["args"]
            if args:
                name += "<" + ", ".join(map(type_name, args)) + ">"
        return name

    def record(item_id, kind, path):
        found.add(f"{kind} {path}")
        if item_id is not None:
            names[item_id] = min(path, names.get(item_id, path), key=lambda p: (p.count("::"), p))

    def children(ids, prefix, seen, *, inherited=False, methods=False):
        for child in ids:
            if child is None:  # stripped tuple field
                continue
            item = index[str(child)]
            if item["visibility"] != "public" and not (inherited and item["visibility"] == "default"):
                continue
            use = item["inner"].get("use")
            if use:
                if hidden(item):
                    continue
                target = index.get(str(use["id"]))
                if target is None:
                    # Preserve the kind across a move that keeps the same public path.
                    if use["is_glob"]:
                        found.add(f"use {prefix}::{use['source']}::*")
                    else:
                        kind = doc["paths"].get(str(use["id"]), {}).get("kind", "use")
                        record(use["id"], kind, f"{prefix}::{use['name']}")
                elif use["is_glob"]:
                    visit(target, prefix, seen, glob=True)
                else:
                    visit(target, f"{prefix}::{use['name']}", seen)
            elif item["name"] is not None:
                visit(item, f"{prefix}::{item['name']}", seen, methods=methods)

    def visit(item, path, seen, *, glob=False, methods=False):
        if item["id"] in seen or hidden(item):
            return
        seen = seen | {item["id"]}
        kind, data = next(iter(item["inner"].items()))
        if not glob:
            label = "method" if methods and kind == "function" else kind
            record(item["id"], label, path)
        if kind == "module":
            children(data["items"], path, seen)
        elif kind == "trait":
            trait_impls.update(data["implementations"])
            children(data["items"], path, seen, inherited=True, methods=True)
        elif kind == "enum":
            children(data["variants"], path, seen, inherited=True)
        elif kind == "union":
            children(data["fields"], path, seen)
        elif kind in ("struct", "variant") and isinstance(data["kind"], dict):
            shape, fields = next(iter(data["kind"].items()))
            children(fields if shape == "tuple" else fields["fields"], path, seen, inherited=kind == "variant")

        if glob or kind not in ("struct", "enum", "union"):
            return
        for impl_id in data["impls"]:
            entry = index[str(impl_id)]
            impl = entry["inner"]["impl"]
            if impl["trait"]:
                trait_impls.add(impl_id)
            elif not hidden(entry):
                children(impl["items"], path, seen, methods=True)

    root = index[str(doc["root"])]
    visit(root, root["name"], set())
    # A conversion can appear under both its input and output. Resolve public
    # names after traversal, using the actual implementing type in either case.
    for impl_id in trait_impls:
        entry = index[str(impl_id)]
        impl = entry["inner"]["impl"]
        if hidden(entry) or impl["is_synthetic"] or impl["blanket_impl"] is not None:
            continue
        prefix = f"<{type_name(impl['for'])} as {path_name(impl['trait'])}>"
        found.add(f"impl {prefix}")
        children(impl["items"], prefix, set(), inherited=True, methods=True)
    return found


def read(path):
    with open(path) as file:
        return inventory(json.load(file))


def main(current, baseline=None):
    old = read(baseline) if baseline else set()
    # semver-checks settles removals, including moves between crates. Only show additions here.
    for line in difflib.unified_diff(sorted(old), sorted(old | read(current)), "baseline", "current", n=0, lineterm=""):
        print(line)


if __name__ == "__main__":
    main(*sys.argv[1:])
