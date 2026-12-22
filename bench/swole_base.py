#!/usr/bin/env python3
"""Pair a base with this tree's swole when the base pins another.

swole's runner refuses a harness that speaks another protocol, so a base from before a bump can't
pair as it is. `commit` prints the commit to pair with instead: the base with only its swole
dependency, in Cargo.toml and Cargo.lock, replaced by this tree's. It prints the base itself when
both pin the same swole or either has none.

`mismatch` tells, after such a pair failed, whether the bump is why: it exits 0 only when the base's
selected benches compile with the base's own swole but not with this tree's, and 3 otherwise. A base
that cannot take this tree's swole at all counts as not compiling with it. SCRATCH, a directory
outside the repository, keeps the builds, so a run's later pairs reuse them.

    bench/swole_base.py commit BASE
    bench/swole_base.py mismatch SCRATCH BASE [CARGO ARGS]
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

PIN = re.compile(r"^swole = .*$", re.M)
# Fixed, so one base and swole always make one commit, whose build swole's worktree keeps warm.
IDENTITY = {
    f"GIT_{role}_{key}": value
    for role in ("AUTHOR", "COMMITTER")
    for key, value in (("NAME", "bench"), ("EMAIL", "bench@localhost"), ("DATE", "@0 +0000"))
}


class Unpairable(Exception):
    """The base cannot take this tree's swole."""


def git(*args: str, stdin: str | None = None, **env: str) -> str:
    done = subprocess.run(
        ["git", *args], input=stdin, stdout=subprocess.PIPE, text=True, check=True, env={**os.environ, **env}
    )
    return done.stdout.strip()


def pinned(manifest: str):
    """The workspace's swole dependency, or None."""
    return tomllib.loads(manifest).get("workspace", {}).get("dependencies", {}).get("swole")


def extract(commit: str, tree: Path) -> None:
    """Write the commit's files into `tree`, outside the repository, whose Cargo config must not reach it."""
    tree.mkdir()
    index = str(tree.with_name(f"{tree.name}.index"))
    git(f"--work-tree={tree}", "read-tree", "-u", "--reset", commit, GIT_INDEX_FILE=index)


def commit(base: str) -> str:
    base = git("rev-parse", "--verify", f"{base}^{{commit}}")
    top = Path(git("rev-parse", "--show-toplevel"))
    os.chdir(top)
    if not (top / "Cargo.toml").exists() or not git("ls-tree", base, "Cargo.toml"):
        return base
    head, old = (top / "Cargo.toml").read_text(), git("show", f"{base}:Cargo.toml") + "\n"
    if pinned(head) is None or pinned(old) is None or pinned(head) == pinned(old):
        return base
    pin = PIN.search(head)
    new, count = PIN.subn(lambda _: pin[0], old) if pin else (old, 0)
    if count != 1 or pinned(new) != pinned(head):
        raise Unpairable("Cargo.toml must pin swole on one `swole = ` line")
    with tempfile.TemporaryDirectory() as directory:
        tree = Path(directory).resolve() / "base"
        extract(base, tree)
        index = f"{tree}.index"
        (tree / "Cargo.toml").write_text(new)
        # Without `--locked`, Cargo re-resolves only the dependency that changed.
        resolve = ["cargo", "metadata", "--format-version", "1"]
        if subprocess.run(resolve, cwd=tree, stdout=subprocess.DEVNULL, check=False).returncode:
            raise Unpairable(f"Cargo cannot resolve {base} with this tree's swole")
        for name in ("Cargo.toml", "Cargo.lock"):
            blob = git("hash-object", "-w", "--stdin", stdin=(tree / name).read_text())
            git("update-index", "--cacheinfo", f"100644,{blob},{name}", GIT_INDEX_FILE=index)
        written = git("write-tree", GIT_INDEX_FILE=index)
    return git("commit-tree", written, "-p", base, "-m", f"{base} with another swole", **IDENTITY)


def selection(args: list[str], packages: list[dict], top: Path, tree: Path) -> list[str]:
    """`args` for the base in `tree`, without the packages, benches and features it lacks, as swole drops them."""
    pairs = list(zip(args, [*args[1:], ""]))
    named = {value for flag, value in pairs if flag == "-p"}
    manifests = {str(tree / Path(value).relative_to(top)) for flag, value in pairs if flag == "--manifest-path"}
    chosen = [package for package in packages if package["name"] in named or package["manifest_path"] in manifests]
    names = {package["name"] for package in chosen}
    benches = {target["name"] for package in chosen for target in package["targets"] if "bench" in target["kind"]}
    # A feature may name any package, as moq-net's does beside kuic's benches.
    features = {f"{package['name']}/{feature}" for package in packages for feature in package["features"]}
    features |= {feature for package in chosen for feature in package["features"]}
    out, rest = [], iter(args)
    for arg in rest:
        if arg not in ("-p", "--bench", "--features", "--manifest-path"):
            out.append(arg)
            continue
        value = next(rest)
        if arg == "--manifest-path":
            value = str(tree / Path(value).relative_to(top))
        elif arg == "--features":
            value = ",".join(feature for feature in value.split(",") if feature in features)
        elif value not in (names if arg == "-p" else benches):
            continue
        out += [arg, value]
    return out if "--bench" in out else []


def compiles(base: str, args: list[str], top: Path, scratch: Path) -> bool:
    """Whether the benches `args` select compile at `base`."""
    tree = scratch / base
    if not tree.exists():
        extract(base, tree)
    metadata = subprocess.run(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=tree,
        stdout=subprocess.PIPE,
        check=True,
    )
    selected = selection(args, json.loads(metadata.stdout)["packages"], top, tree)
    if not selected:
        return True
    # Every check of a run shares the dependencies this builds, outside the measured builds' target.
    env = {**os.environ, "CARGO_TARGET_DIR": str(scratch / "target")}
    return subprocess.run(["cargo", "check", *selected], cwd=tree, env=env, check=False).returncode == 0


def mismatch(scratch: Path, base: str, args: list[str]) -> bool:
    base = git("rev-parse", "--verify", f"{base}^{{commit}}")
    top = Path(git("rev-parse", "--show-toplevel"))
    try:
        rebuilt = commit(base)
    except Unpairable:
        return compiles(base, args, top, scratch)
    if rebuilt == base:
        return False
    return not compiles(rebuilt, args, top, scratch) and compiles(base, args, top, scratch)


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["commit", base]:
            print(commit(base))
        case ["mismatch", scratch, base, *args]:
            sys.exit(0 if mismatch(Path(scratch).resolve(), base, args) else 3)
        case _:
            sys.exit(__doc__.strip().split("\n\n")[-1])
