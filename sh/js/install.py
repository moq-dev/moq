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


def fingerprint(scripts):
    digest = hashlib.sha256(subprocess.check_output(["bun", "--version"]))
    # Include the postinstall build inputs as well as dependency manifests.
    if scripts:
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
parser.add_argument("--no-scripts", action="store_true", help="install dependencies without running package scripts")
args = parser.parse_args()

# Keep Bun's cache on the usual per-user cache filesystem so checkouts on
# /scratch can hardlink packages instead of copying them across filesystems.
os.environ.setdefault(
    "BUN_INSTALL_CACHE_DIR",
    os.path.join(os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache"), "bun/install/cache"),
)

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
    deps = ROOT / "node_modules/.moq-install-no-scripts"
    full = ROOT / "node_modules/.moq-install"
    stamp = deps if args.no_scripts else full
    reusable = (deps, full) if args.no_scripts else (full,)
    if not any(path.exists() and path.read_text() == fingerprint(not args.no_scripts) for path in reusable) or (
        not args.no_scripts and not (ROOT / "js/libav/dist/libav-opus-aac-af.mjs").exists()
    ):
        # Both stamps describe the same tree. Invalidate both even if Bun fails midway.
        deps.unlink(missing_ok=True)
        full.unlink(missing_ok=True)
        command = ["bun", "install"]
        if args.mode == "frozen":
            command.append("--frozen-lockfile")
        if args.no_scripts:
            command.append("--ignore-scripts")
        subprocess.run(command, cwd=ROOT, check=True)
        deps.write_text(fingerprint(False))
        if not args.no_scripts:
            full.write_text(fingerprint(True))
