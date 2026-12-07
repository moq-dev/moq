#!/usr/bin/env bash
# Run `biome check --error-on-warnings` over the files git knows (tracked, plus untracked and
# not ignored) instead of walking the directory tree. Biome warns "Dereferenced symlink" on a
# dangling symlink even inside an ignored directory, and mbx's `target` link dangles while
# another check is still creating the build directory it points to. Git never lists ignored
# paths, so the link stays out of Biome's sight, and no check has to wait for another.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
export LC_ALL=C

# Tracked files deleted from the working tree are still listed, and Biome errors on them.
comm -z -23 \
    <(git ls-files -z --cached --others --exclude-standard | sort -zu) \
    <(git ls-files -z --deleted | sort -zu) |
    xargs -0 bun biome check --error-on-warnings "$@"
