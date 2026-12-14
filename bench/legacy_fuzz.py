#!/usr/bin/env python3
"""Name a paired run's base's pre-rename `fuzz` feature beside each `<package>/_fuzz`.

The fuzz-hook feature was `fuzz` before its rename to `_fuzz`. swole passes each side only the
features it declares but fails one neither side does, so `fuzz` is added only when the base's
`rs/<package>/Cargo.toml` declares it. Delete once no compared base predates the rename.

    bench/legacy_fuzz.py BASE FEATURES   # prints FEATURES (comma-separated), extended
"""

import subprocess
import sys

import tomllib


def declares(manifest: str, feature: str) -> bool:
    return feature in tomllib.loads(manifest).get("features", {})


def features(base: str, wanted: str) -> str:
    subprocess.run(["git", "rev-parse", "--verify", "--quiet", f"{base}^{{commit}}"], capture_output=True, check=True)
    out = []
    for feature in wanted.split(","):
        out.append(feature)
        package, _, name = feature.rpartition("/")
        if not package or name != "_fuzz":
            continue
        shown = subprocess.run(
            ["git", "show", f"{base}:rs/{package}/Cargo.toml"], capture_output=True, text=True, check=False
        )
        # A package the base lacks has no spelling of its own to add.
        if shown.returncode == 0 and declares(shown.stdout, "fuzz"):
            out.append(f"{package}/fuzz")
    return ",".join(out)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__.strip().splitlines()[-1].strip())
    print(features(sys.argv[1], sys.argv[2]))
