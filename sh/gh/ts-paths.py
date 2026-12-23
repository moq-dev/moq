#!/usr/bin/env python3
"""Fail when .github/suites.toml's crate paths for the ts suite differ from the workspace crates test/ts/run.sh builds.

They cover exactly the activated closure of run.sh's `-p` packages with their
default features: a crate outside it must not select the expensive suite, and a
crate inside it must. crates.io dependencies are covered by the Cargo.lock path.
"""

import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SUITES = ROOT / ".github/suites.toml"
HARNESS = ROOT / "test/ts/run.sh"
# ts.yml's ubuntu-latest runner, so target-specific dependencies resolve the same on any host.
TARGET = "x86_64-unknown-linux-gnu"


def built_dirs(tree: str, metadata: dict) -> set[str]:
    """Workspace-relative directories of the workspace packages in `cargo tree --format {p}` output.

    Packages are matched by name and version, never by the printed source path, which can contain
    spaces or parentheses. Paths come from `cargo metadata --no-deps`, in cargo's own syntax, which
    is `C:\\...` on Windows even under MSYS or Cygwin.
    """
    root = metadata["workspace_root"].replace("\\", "/").rstrip("/") + "/"
    members = {
        (package["name"], f"v{package['version']}"): package["manifest_path"]
        .replace("\\", "/")
        .removeprefix(root)
        .removesuffix("/Cargo.toml")
        for package in metadata["packages"]
    }
    return {members[key] for key in (tuple(line.split()[:2]) for line in tree.splitlines()) if key in members}


def cargo(*args: str) -> str:
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout


def main() -> None:
    packages = sorted(set(re.findall(r"(?<![\w-])-p ([\w-]+)", HARNESS.read_text())))
    if not packages:
        sys.exit(f"error: no `-p` packages found in {HARNESS.relative_to(ROOT)}")

    tree = cargo(
        "tree",
        "--locked",
        "--target",
        TARGET,
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}",
        *(arg for p in packages for arg in ("-p", p)),
    )
    built = built_dirs(tree, json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1")))

    # Every crate directory, even one whose crate is gone; the rest are the harness's own inputs.
    paths = tomllib.loads(SUITES.read_text())["suites"]["ts"]["paths"]
    declared = {path.rstrip("/") for path in paths if path.startswith("rs/") and path.endswith("/")}

    missing, extra = sorted(built - declared), sorted(declared - built)
    for path in missing:
        print(f'error: {SUITES.relative_to(ROOT)} misses "{path}/", which `just test ts` builds', file=sys.stderr)
    for path in extra:
        print(
            f'error: {SUITES.relative_to(ROOT)} lists "{path}/" for ts, which `just test ts` does not build',
            file=sys.stderr,
        )
    if missing or extra:
        sys.exit(1)


if __name__ == "__main__":
    main()
