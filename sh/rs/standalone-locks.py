#!/usr/bin/env python3
"""Refresh the tracked Cargo.lock files outside the root workspace after a manifest change.

Usage: python3 sh/rs/standalone-locks.py [--check|--land]

A plain relock takes the newest release of whatever a path dependency newly requires, so
its result changes with the registry. This one keeps every pin Cargo still accepts and
moves the rest to the root Cargo.lock's version, the one the workspace already chose.

--check  fail instead when a lock is stale.
--land   for `quest land` (quest.toml's [land.generated]): fail when a lock would gain a
         registry package neither it nor the root lock had, or lose a pin the pull
         request chose, since both are the author's to decide.
"""

import re
import subprocess
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def external(text):
    """The `(name, version, source)` of each package a parsed Cargo.lock takes from outside the tree."""
    packages = tomllib.loads(text).get("package", [])
    return {(p["name"], p["version"], p["source"]) for p in packages if "source" in p}


def compatible(version):
    """The part of a version Cargo allows one package of: up to its first nonzero number."""
    numbers = re.split(r"[-+]", version)[0].split(".")
    nonzero = next((i for i, number in enumerate(numbers) if number != "0"), len(numbers) - 1)
    return tuple(numbers[: nonzero + 1])


def same(pin, pins):
    """The versions in `pins` that would take `pin`'s place."""
    name, version, source = pin
    return sorted(v for n, v, s in pins if (n, s) == (name, source) and compatible(v) == compatible(version))


def cargo(manifest, *args, quiet=False):
    result = subprocess.run(
        ["cargo", *args, "--manifest-path", manifest], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True
    )
    if result.returncode != 0 and not quiet:
        raise RuntimeError(f"{manifest}: {result.stderr.strip()}")
    return result.returncode == 0


def relock(lock, root):
    """Update one lock, returning the packages it gained that `root` does not pin."""
    manifest = lock.with_name("Cargo.toml")
    old = external(lock.read_text())
    cargo(manifest, "metadata", "--format-version", "1")
    tried = set()

    def move():
        """Put one gained package back at its old version, or else the root's, where Cargo accepts it."""
        for pin in sorted(external(lock.read_text()) - old):
            name, version, _ = pin
            for target in same(pin, old) + ([] if pin in root else same(pin, root)):
                attempt = (name, version, target)
                if attempt in tried:
                    continue
                tried.add(attempt)
                if cargo(manifest, "update", f"{name}@{version}", "--precise", target, quiet=True):
                    return True
        return False

    while move():
        pass
    return external(lock.read_text()) - old - root


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def dropped(lock):
    """The pins the pull request gave `lock` that the result replaces with another version.

    A merge that conflicts in a generated file starts from the base's copy, so a deliberate
    upgrade would vanish. The watcher's merge has the pull request's head as its first
    parent and the base as its second.
    """
    parents = git("log", "-1", "--format=%P").split()
    if len(parents) != 2:
        return set()
    fork = git("merge-base", *parents).strip()

    def at(commit):
        return external(git("show", f"{commit}:{lock}")) if git("ls-tree", commit, "--", str(lock)) else set()

    result = external(lock.read_text())
    return {pin for pin in at(parents[0]) - at(fork) - result if same(pin, result)}


def main():
    mode = sys.argv[1] if len(sys.argv) == 2 else None
    if len(sys.argv) > 2 or mode not in (None, "--check", "--land"):
        raise SystemExit("usage: python3 sh/rs/standalone-locks.py [--check|--land]")
    root = external(Path("Cargo.lock").read_text())

    def run(lock):
        try:
            if mode == "--check":
                cargo(lock.with_name("Cargo.toml"), "metadata", "--format-version", "1", "--locked")
                return []
            gained = relock(lock, root)
            if mode is None:
                return []
            return [f"{lock}: {n} {v} is in neither the old lock nor the root one" for n, v, _ in sorted(gained)] + [
                f"{lock}: the pull request's {n} {v} would be lost" for n, v, _ in sorted(dropped(lock))
            ]
        except RuntimeError as error:
            return [str(error)]

    locks = [Path(path) for path in git("ls-files", "-z", "**/Cargo.lock").split("\0") if path and path != "Cargo.lock"]
    with ThreadPoolExecutor() as pool:
        errors = [error for found in pool.map(run, locks) for error in found]
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if errors:
        raise SystemExit("error: standalone locks need `just rs standalone-locks` and a review of what moved")


if __name__ == "__main__":
    main()
