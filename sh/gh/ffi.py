#!/usr/bin/env python3
"""Select shared native libraries and check an independent FFI publisher."""

import json
import os
import re
import sys
from pathlib import Path

LANGUAGES = {
    "go": ("Release Go FFI", "Publish to Go module mirror"),
    "kotlin": ("Release Kotlin FFI", "Publish to maven.moq.dev"),
    "swift": ("Release Swift FFI", "Publish to Swift Package mirror"),
}


def output(key, value):
    with open(os.environ["GITHUB_OUTPUT"], "a") as file:
        file.write(f"{key}={value}\n")


def selection():
    prefix = os.environ["LIB_PREFIX"]
    if prefix not in ("default", *LANGUAGES):
        raise ValueError(f"unsupported native artifact prefix: {prefix}")
    targets = json.loads(os.environ["BUILD_TARGETS"])
    if not isinstance(targets, list) or not targets:
        raise ValueError("BUILD_TARGETS must be a nonempty JSON array")
    if any(not isinstance(t, str) or not re.fullmatch(r"[a-z0-9_]+(?:-[a-z0-9_]+)+", t) for t in targets):
        raise ValueError("invalid Rust target")
    if len(set(targets)) != len(targets):
        raise ValueError("duplicate Rust targets")
    return prefix, targets


def pattern():
    prefix, targets = selection()
    suffix = targets[0] if len(targets) == 1 else "{" + ",".join(targets) + "}"
    output("pattern", f"{prefix}-lib-{suffix}")


def stage():
    prefix, targets = selection()
    raw = Path("libs-raw")
    sources = [raw / f"{prefix}-lib-{target}" for target in targets]
    # download-artifact flattens a single matching artifact even without merge.
    if len(targets) == 1 and raw.is_dir() and not sources[0].exists() and all(p.is_file() for p in raw.iterdir()):
        sources = [raw]
    for source in sources:
        if not source.is_dir() or not any(source.iterdir()):
            raise ValueError(f"missing native library artifact: {source}")
    Path("libs").mkdir(exist_ok=True)
    for source, target in zip(sources, targets):
        source.rename(Path("libs") / target)


def main():
    match sys.argv[1:]:
        case ["pattern"]:
            pattern()
        case ["stage"]:
            stage()
        case _:
            raise ValueError("usage: ffi.py pattern|stage")


if __name__ == "__main__":
    main()
