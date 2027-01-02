#!/usr/bin/env python3
"""Fail unless the swole runner in flake.lock and every tracked Cargo.lock harness are one commit.

swole's runner refuses another protocol's harness, and only the weekly benchmarks run both.
"""

import json
import subprocess
import tomllib
from pathlib import Path


def lockfiles(root: Path) -> list[Path]:
    listed = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "Cargo.lock", "**/Cargo.lock"],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout
    return [Path(path) for path in sorted(filter(None, listed.split("\0")))]


def check(root: Path, locks: list[Path] | None = None) -> None:
    nodes = json.loads((root / "flake.lock").read_text())["nodes"]
    runner = nodes[nodes["root"]["inputs"]["swole"]]["locked"]["rev"]
    checked = locks if locks is not None else lockfiles(root)
    errors = []
    seen = 0
    for rel in checked:
        packages = tomllib.loads((root / rel).read_text()).get("package", [])
        has_swole = any(package["name"] == "swole" for package in packages)
        if not has_swole and rel != Path("Cargo.lock"):
            continue
        seen += 1
        # A copy from a registry or a path has no commit, so its source stands in and never matches.
        harness = {
            package.get("source", "a path").rsplit("#", 1)[-1] for package in packages if package["name"] == "swole"
        }
        if harness != {runner}:
            errors.append(f"{rel} pins {sorted(harness)}")
    if seen == 0:
        raise SystemExit(f"swole missing from Cargo.lock; flake.lock pins {runner}")
    if errors:
        raise SystemExit(f"swole differs: flake.lock pins {runner}, {', '.join(errors)}; bump them together")


if __name__ == "__main__":
    check(Path.cwd())
