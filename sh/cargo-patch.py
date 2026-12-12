#!/usr/bin/env python3
"""Fail on a tracked Cargo dependency override.

Every build resolves the crates crates.io users get: a git or path consumer never inherits a
`[patch]`, and `cargo publish` ignores it, so a tracked one tests what nobody ships. A change
spanning another repository lands there first; then bump to the published version.
"""

import subprocess
import sys
from pathlib import Path

import tomllib

root = Path(__file__).resolve().parent.parent


def tracked(*patterns: str) -> list[str]:
    out = subprocess.run(["git", "ls-files", "-z", "--", *patterns], cwd=root, check=True, capture_output=True)
    return [name for name in out.stdout.decode().split("\0") if name]


failed = False
manifests = tracked("Cargo.toml", "*/Cargo.toml")
configs = tracked(".cargo/config.toml", ".cargo/config", "*/.cargo/config.toml", "*/.cargo/config")
for name in manifests + configs:
    path = root / name
    if not path.exists():
        continue  # Deleted in the working tree but still in the index.
    with path.open("rb") as file:
        document = tomllib.load(file)
    keys = {"patch"} if name in manifests else {"patch", "paths"}
    for key in sorted(keys & document.keys()):
        print(f"error: {name} sets top-level `{key}`; publish the change and bump to it instead", file=sys.stderr)
        failed = True
sys.exit(1 if failed else 0)
