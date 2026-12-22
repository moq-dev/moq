"""Hash the third-party packages each workspace crate locks, for `sh/api-diff/run.sh`.

Usage: python3 sh/api-diff/locked.py

Prints `<crate> <hash>` for every workspace crate in the root Cargo.lock. The diff
documents a released crate against these same versions, so a baseline cached under
other ones is stale. Each crate hashes only what it reaches, so an unrelated bump
keeps its baseline, and never through `workspace-hack`, which reaches everything.
"""

import hashlib
import importlib.util
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("lock_seeds", ROOT / "sh/rs/lock-seeds.py")
lock_seeds = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(lock_seeds)


def third_party(crate, index, resolve):
    """The registry and git packages `crate` reaches, through other workspace crates too."""
    seen, stack = {crate}, [crate]
    while stack:
        for entry in index[stack.pop()].get("dependencies", []):
            key = resolve(entry)
            if key not in seen and (key[0], key[2]) != (lock_seeds.HACK, None):
                seen.add(key)
                stack.append(key)
    return sorted(key for key in seen if key[2] is not None)


def main():
    index = lock_seeds.packages(lock_seeds.current("Cargo.lock"))
    resolve = lock_seeds.resolver(index)
    for crate in sorted(key for key in index if key[2] is None):
        locked = json.dumps(third_party(crate, index, resolve))
        print(crate[0], hashlib.sha256(locked.encode()).hexdigest())


if __name__ == "__main__":
    main()
