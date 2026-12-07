#!/usr/bin/env bash
# Run `biome check --error-on-warnings` over the files git knows (tracked, plus untracked and
# not ignored) instead of walking the directory tree. Biome warns "Dereferenced symlink" on a
# dangling symlink even inside an ignored directory, and mbx's `target` link dangles while
# another check is still creating the build directory it points to. Git never lists ignored
# paths, so the link stays out of Biome's sight, and no check has to wait for another.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

# Tracked files deleted from the working tree are still listed, and Biome errors on them.
# Filtering in Bash avoids `comm -z`, which BSD `comm` (macOS host toolchains) lacks.
files=()
while IFS= read -r -d '' file; do
    if [[ -e "$file" ]]; then files+=("$file"); fi
done < <(git ls-files -z --cached --others --exclude-standard)

printf '%s\0' "${files[@]}" | xargs -0 bun biome check --error-on-warnings "$@"
