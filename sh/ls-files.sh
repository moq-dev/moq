#!/usr/bin/env bash
# Print the working tree's files that match the git pathspecs given, tracked and
# new alike, skipping ignored ones and those deleted from the working tree, which
# no formatter can read: NUL-separated, for `xargs -0 -r`. quest.toml's lint
# tasks list their files with it.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
git ls-files -z --cached --others --exclude-standard -- "$@" | while IFS= read -r -d '' file; do
    [[ ! -f "$file" ]] || printf '%s\0' "$file"
done
