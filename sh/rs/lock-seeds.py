"""Print the workspace crates a root Cargo.toml or Cargo.lock change reaches, or `ALL`.

Usage: python3 sh/rs/lock-seeds.py BASE

Compares BASE's root Cargo.toml and Cargo.lock with the working tree's. Cargo.lock
resolves every feature on every target, so walking its dependency edges backwards
from each changed third-party package finds every workspace crate that can build it,
optional features included. The walk stops at workspace crates (sh/rs/select.sh
takes their dependents from there) and never crosses `workspace-hack`, whose
feature-unification edges would otherwise reach every crate whether it uses the
package or not. A removed package is walked in BASE's lockfile, any other in the
working tree's. Anything it cannot place prints `ALL`: a change outside the
lockfile's packages or the root manifest's `[workspace.dependencies]`, or a changed
package no workspace crate reaches.
"""

import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HACK = "workspace-hack"
DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def packages(lock):
    """Each package of a parsed Cargo.lock by `(name, version, source)`."""
    return {(p["name"], p["version"], p.get("source")): p for p in lock.get("package", [])}


def resolver(index):
    """Resolve a Cargo.lock dependency entry (`name`, `name version`, or `name version (source)`) to its key."""
    by_name = {}
    for key in index:
        by_name.setdefault(key[0], []).append(key)

    def resolve(entry):
        match = re.fullmatch(r"(\S+)(?: (\S+))?(?: \((.+)\))?", entry)
        name, version, source = match.groups()
        found = [
            key
            for key in by_name.get(name, [])
            # A git source's entry leaves off the `#<commit>` its package's source ends with.
            if (version is None or key[1] == version) and (source is None or (key[2] or "").split("#")[0] == source)
        ]
        # A path package has no source to name, so an entry without one means it when a
        # registry package shares its name and version.
        if len(found) > 1 and source is None:
            found = [key for key in found if key[2] is None]
        if len(found) != 1:
            raise ValueError(f"Cargo.lock entry {entry!r} matches {len(found)} packages")
        return found[0]

    return resolve


def dependents(index):
    """Each package's direct dependents, by key."""
    resolve = resolver(index)
    reverse = {key: set() for key in index}
    for key, package in index.items():
        for entry in package.get("dependencies", []):
            reverse[resolve(entry)].add(key)
    return reverse


def reached(key, reverse):
    """The workspace crates whose build includes `key`, never through workspace-hack."""
    crates, seen, stack = set(), {key}, [key]
    while stack:
        for parent in reverse[stack.pop()]:
            if parent in seen:
                continue
            seen.add(parent)
            if parent[0] == HACK and parent[2] is None:
                continue
            if parent[2] is None:
                crates.add(parent[0])
            else:
                stack.append(parent)
    return crates


def lock_seeds(old, new):
    """Workspace crates a Cargo.lock change reaches, or None when it cannot place one."""
    if {k: v for k, v in old.items() if k != "package"} != {k: v for k, v in new.items() if k != "package"}:
        return None
    before, after = packages(old), packages(new)
    reverse = {"old": dependents(before), "new": dependents(after)}
    seeds = set()
    for key in before.keys() | after.keys():
        if before.get(key) == after.get(key):
            continue
        # A workspace crate's own entry: its dependency list moved, so it rebuilds.
        if key[2] is None:
            if key[0] != HACK:
                seeds.add(key[0])
            continue
        crates = reached(key, reverse["new" if key in after else "old"])
        if not crates:
            return None
        seeds |= crates
    return seeds


def shared(manifest):
    """The root manifest without `[workspace.dependencies]`: what every crate reads."""
    workspace = {k: v for k, v in manifest.get("workspace", {}).items() if k != "dependencies"}
    return {**{k: v for k, v in manifest.items() if k != "workspace"}, "workspace": workspace}


def manifest_seeds(old, new, members):
    """Workspace crates a root Cargo.toml change reaches, or None for a change every crate shares.

    `members` maps each workspace crate's name to its parsed manifest.
    """
    if shared(old) != shared(new):
        return None
    before = old.get("workspace", {}).get("dependencies", {})
    after = new.get("workspace", {}).get("dependencies", {})
    changed = {key for key in before.keys() | after.keys() if before.get(key) != after.get(key)}
    seeds = set()
    for name, manifest in members.items():
        tables = [manifest.get(table, {}) for table in DEPENDENCY_TABLES]
        tables += [
            target.get(table, {}) for target in manifest.get("target", {}).values() for table in DEPENDENCY_TABLES
        ]
        if any(
            isinstance(spec, dict) and spec.get("workspace") is True and key in changed
            for table in tables
            for key, spec in table.items()
        ):
            seeds.add(name)
    return seeds


def at(base, path):
    """`path` as committed at `base`, parsed; empty when absent there."""
    shown = subprocess.run(["git", "show", f"{base}:{path}"], cwd=ROOT, capture_output=True)
    if shown.returncode != 0:
        exists = subprocess.run(["git", "cat-file", "-e", f"{base}^{{commit}}"], cwd=ROOT, capture_output=True)
        if exists.returncode != 0:
            raise SystemExit(f"error: {base} is not a commit")
        return {}
    return tomllib.loads(shown.stdout.decode())


def current(path):
    """`path` in the working tree, parsed; empty when absent."""
    file = ROOT / path
    return tomllib.loads(file.read_text()) if file.exists() else {}


def workspace_manifests(metadata_text=None):
    """Each workspace crate's parsed manifest, by name, from the working tree."""
    if metadata_text:
        metadata = json.loads(metadata_text)
    else:
        metadata = json.loads(
            subprocess.run(
                ["cargo", "metadata", "--format-version", "1", "--no-deps"],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            ).stdout
        )
    return {
        package["name"]: tomllib.loads(Path(package["manifest_path"]).read_text()) for package in metadata["packages"]
    }


def main():
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] != "--metadata-stdin"):
        raise SystemExit("usage: python3 sh/rs/lock-seeds.py BASE [--metadata-stdin]")
    base = sys.argv[1]
    seeds = set()
    old, new = at(base, "Cargo.toml"), current("Cargo.toml")
    metadata_text = sys.stdin.read() if len(sys.argv) == 3 else ""
    if old != new:
        found = manifest_seeds(old, new, workspace_manifests(metadata_text))
        if found is None:
            print("ALL")
            return
        seeds |= found
    old, new = at(base, "Cargo.lock"), current("Cargo.lock")
    if old != new:
        found = lock_seeds(old, new)
        if found is None:
            print("ALL")
            return
        seeds |= found
    for seed in sorted(seeds):
        print(seed)


if __name__ == "__main__":
    main()
