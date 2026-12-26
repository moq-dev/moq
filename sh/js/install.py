#!/usr/bin/env python3
"""Install the workspace once per dependency configuration, under a checkout lock."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def tracked(*pathspecs):
    command = ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", *pathspecs]
    return set(filter(None, subprocess.check_output(command, cwd=ROOT).split(b"\0")))


def add_files(digest, names):
    for name in sorted(names):
        digest.update(name)
        path = ROOT / name.decode()
        digest.update(path.read_bytes() if path.exists() else b"missing")


def libav_source():
    """What js/libav/build.ts installs: the Nix derivation, or npm's tarball without Nix."""
    if shutil.which("nix") is None:
        return "npm"
    # The derivation names every input it builds from, so an unrelated flake edit keeps it.
    # Evaluating takes a second, so remember the answer for the files that decide it.
    digest = hashlib.sha256()
    add_files(
        digest,
        tracked(
            "flake.nix",
            "flake.lock",
            "js/libav/build.ts",
            "js/libav/index.d.ts",
            "js/libav/package.json",
            "js/libav/package.nix",
            "js/libav/README.md",
            "js/libav/stage.ts",
        ),
    )
    memo = ROOT / ".tmp/libav-derivation"
    key = digest.hexdigest()
    if memo.exists():
        known, derivation = memo.read_text().split()
        if known == key:
            return derivation
    derivation = subprocess.check_output(["nix", "eval", "--raw", ".#moq-libav.drvPath"], cwd=ROOT, text=True).strip()
    memo.write_text(f"{key} {derivation}")
    return derivation


def fingerprint():
    digest = hashlib.sha256(subprocess.check_output(["bun", "--version"]))
    # Include the postinstall build inputs as well as dependency manifests.
    digest.update(libav_source().encode())
    manifest = json.loads((ROOT / "package.json").read_text())
    manifests = {b"package.json"}
    for workspace in manifest["workspaces"]:
        matches = list(ROOT.glob(workspace))
        # Exact workspace paths still contribute when their manifest was deleted.
        for directory in matches or [ROOT / workspace]:
            manifests.add(str((directory / "package.json").relative_to(ROOT)).encode())
    add_files(
        digest,
        tracked(
            "bun.lock",
            "patches",
            "js/libav/build.ts",
            "js/libav/index.d.ts",
            "js/libav/package.json",
            "js/libav/README.md",
            "js/libav/stage.ts",
        )
        | manifests,
    )
    return digest.hexdigest()


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("mode", choices=("frozen", "update"))
args = parser.parse_args()

(ROOT / ".tmp").mkdir(exist_ok=True)
with (ROOT / ".tmp/bun-install.lock").open("ab") as lock:
    # Native Windows supports sequential recipes; Unix coordinates parallel runs.
    if os.name != "nt":
        import fcntl

        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            print("waiting for another workspace dependency install", file=sys.stderr, flush=True)
            fcntl.flock(lock, fcntl.LOCK_EX)
    current = fingerprint()
    stamp = ROOT / "node_modules/.moq-install"
    # Identical inputs reuse the tree while other invocations consume it.
    # Dependency edits invalidate it; stop consumers before changing inputs.
    if (
        not stamp.exists()
        or stamp.read_text() != current
        or not (ROOT / "js/libav/dist/libav-opus-aac-af.mjs").exists()
    ):
        stamp.unlink(missing_ok=True)
        subprocess.run(
            ["bun", "install", *(["--frozen-lockfile"] if args.mode == "frozen" else [])], cwd=ROOT, check=True
        )
        stamp.write_text(fingerprint())
