#!/usr/bin/env python3
"""Fail unless the swole runner in flake.lock and the harness in Cargo.lock are one commit.

swole's runner refuses another release's harness, and only the weekly benchmarks run both.
"""

import json
import sys
import tomllib
from pathlib import Path

packages = tomllib.loads(Path("Cargo.lock").read_text())["package"]
harness = {package["source"].rsplit("#", 1)[1] for package in packages if package["name"] == "swole"}
nodes = json.loads(Path("flake.lock").read_text())["nodes"]
runner = nodes[nodes["root"]["inputs"]["swole"]]["locked"]["rev"]
if harness != {runner}:
    sys.exit(f"swole differs: flake.lock pins {runner}, Cargo.lock {sorted(harness)}; bump both together")
