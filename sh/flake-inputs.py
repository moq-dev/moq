"""Print the root flake inputs a flake.lock change moves, or `full` when its shape changed.

Usage: python3 sh/flake-inputs.py BASE

Compares BASE's flake.lock with the working tree's. Each root input is compared by
its whole resolved tree: its own lock and, recursively, every input it reads, with
`follows` paths resolved, so a `quest` bump that also moves the nixpkgs moq follows
from it moves `nixpkgs` too. Prints the moved inputs, space-separated, or `full` when
the lockfile's version or root inputs changed or BASE has none. sh/dispatch.sh
narrows the selection only when every moved input is one a module names in `flake=`.
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def resolve(lock, target):
    """The node an input target names: a node name, or a `follows` path from the root."""
    nodes = lock["nodes"]
    if isinstance(target, str):
        return target
    node = lock["root"]
    for name in target:
        node = resolve(lock, nodes[node]["inputs"][name])
    return node


def tree(lock, node, seen=()):
    """A node's lock and its inputs' trees, as one comparable value."""
    # An input may follow back to a node above it, as token-max's `quest` does: name the
    # ancestor by how far up it is, since its own tree is the one being compared.
    if node in seen:
        return {"up": len(seen) - seen.index(node)}
    entry = lock["nodes"][node]
    inputs = entry.get("inputs", {})
    return {
        "locked": entry.get("locked"),
        "original": entry.get("original"),
        "flake": entry.get("flake", True),
        "inputs": {name: tree(lock, resolve(lock, target), (*seen, node)) for name, target in sorted(inputs.items())},
    }


def moved(old, new):
    """The root inputs whose resolved trees differ, or None when the lockfile's shape changed."""
    if old.get("version") != new.get("version"):
        return None
    before = old["nodes"][old["root"]].get("inputs", {})
    after = new["nodes"][new["root"]].get("inputs", {})
    if before.keys() != after.keys():
        return None
    return {name for name in before if tree(old, resolve(old, before[name])) != tree(new, resolve(new, after[name]))}


def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: python3 sh/flake-inputs.py BASE")
    shown = subprocess.run(["git", "show", f"{sys.argv[1]}:flake.lock"], cwd=ROOT, capture_output=True)
    path = ROOT / "flake.lock"
    if shown.returncode != 0 or not path.exists():
        print("full")
        return
    inputs = moved(json.loads(shown.stdout), json.loads(path.read_text()))
    print("full" if inputs is None else " ".join(sorted(inputs)))


if __name__ == "__main__":
    main()
