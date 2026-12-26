#!/usr/bin/env python3
"""Format changed Rust files owned by the workspace."""

import json
import os
import subprocess
from pathlib import Path

root = Path(__file__).resolve().parents[2]
changed = Path(os.environ["MOQ_CHANGED_FILES"]).read_text().splitlines()
metadata = json.loads(
    subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=root)
)
roots = [Path(package["manifest_path"]).parent.resolve() for package in metadata["packages"]]
for package in metadata["packages"]:
    roots.extend(Path(target["src_path"]).resolve().parent for target in package["targets"])
files = []
for name in changed:
    path = (root / name).resolve()
    if path.suffix != ".rs" or not path.is_file():
        continue
    if path.is_relative_to(root / "fuzz") or any(path.is_relative_to(package) for package in roots):
        files.append(str(path.relative_to(root)))
if files:
    subprocess.run(["rustfmt", "--edition", "2024", "--check", *files], cwd=root, check=True)
