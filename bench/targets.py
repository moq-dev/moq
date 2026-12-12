#!/usr/bin/env python3
"""Print the Cargo arguments that select every bench target, one per line.

`just bench` runs this when given no Cargo arguments: Cargo's defaults leave out members
outside `default-members` (moq-gst) and every target behind `required-features` (most of
moq-net's). Each target is named rather than selected with `--benches`, which also builds every
library's unit tests. With a base commit, the selection also covers the targets only the base
has, so a paired run reports their removal; swole builds on each side only those it has.
Cargo rejects a feature its package doesn't declare, and both sides take the same arguments,
so a required feature only one side declares is left out: a target that needs it beyond its
side's defaults fails that pair until swole resolves features per side
(https://github.com/kixel-ai/swole/issues/258).

    bench/targets.py [BASE]
"""

import fnmatch
import subprocess
import sys
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parent.parent


def git(*args: str) -> str:
    return subprocess.run(["git", "-C", str(ROOT), *args], check=True, capture_output=True, text=True).stdout


class Tree:
    """The working tree, or a commit's tree when `rev` is set."""

    def __init__(self, rev: str | None):
        self.rev = rev

    def read(self, path: str) -> dict:
        if self.rev is None:
            text = (ROOT / path).read_text()
        else:
            text = git("show", f"{self.rev}:{path}")
        return tomllib.loads(text)

    def manifests(self) -> list[str]:
        if self.rev is None:
            # The files on disk Git tracks or doesn't ignore, so ignored fuzz corpora aren't walked.
            listed = git("ls-files", "--cached", "--others", "--exclude-standard", "--", "rs").splitlines()
            files = [f for f in listed if (ROOT / f).exists()]
        else:
            files = git("ls-tree", "-r", "--name-only", self.rev, "--", "rs").splitlines()
        return [f for f in files if f.endswith("/Cargo.toml")]


def matches(path: str, pattern: str) -> bool:
    """Whether `path` matches a Cargo member glob, whose `*` stays within one directory."""
    parts, globs = path.split("/"), pattern.split("/")
    return len(parts) == len(globs) and all(fnmatch.fnmatchcase(p, g) for p, g in zip(parts, globs))


def targets(tree: Tree) -> tuple[set[str], set[str], dict[str, set[str]]]:
    """Every workspace member's bench target names, the `package/feature`s they require, and
    each package's declared features."""
    workspace = tree.read("Cargo.toml")["workspace"]
    members = workspace.get("members", [])
    exclude = workspace.get("exclude", [])
    names: set[str] = set()
    features: set[str] = set()
    declared: dict[str, set[str]] = {}
    for manifest in tree.manifests():
        member = manifest.removesuffix("/Cargo.toml")
        if not any(matches(member, m) for m in members):
            continue
        if any(matches(member, e) for e in exclude):
            continue
        package = tree.read(manifest)
        name = package.get("package", {}).get("name")
        if name is None:
            continue
        optional = {
            dep
            for dep, spec in package.get("dependencies", {}).items()
            if isinstance(spec, dict) and spec.get("optional")
        }
        declared[name] = set(package.get("features", {})) | optional
        for bench in package.get("bench", []):
            names.add(bench["name"])
            features.update(f"{name}/{feature}" for feature in bench.get("required-features", []))
    return names, features, declared


def main() -> None:
    base = sys.argv[1] if len(sys.argv) > 1 else None
    names, features, declared = targets(Tree(None))
    if base is not None:
        base_names, base_features, base_declared = targets(
            Tree(git("rev-parse", "--verify", f"{base}^{{commit}}").strip())
        )
        names |= base_names
        features = {
            feature
            for feature in features | base_features
            if all(
                feature.split("/", 1)[1] in side[feature.split("/", 1)[0]]
                for side in (declared, base_declared)
                if feature.split("/", 1)[0] in side
            )
        }
    print("--workspace")
    for name in sorted(names):
        print("--bench")
        print(name)
    print("--features")
    print(",".join(sorted(features)))


if __name__ == "__main__":
    main()
