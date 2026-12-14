#!/usr/bin/env python3
"""Compatibility entry point for benchmark drivers that pass an inherited descriptor."""

import os
import sys
from pathlib import Path

xtask = Path(__file__).resolve().parents[1] / "sh/xtask"
os.execv(xtask, [str(xtask), "harness", "lock", *sys.argv[1:]])
