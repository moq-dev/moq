#!/usr/bin/env bash
# Run `biome check --error-on-warnings` over the files git knows (tracked, plus untracked and
# not ignored) instead of walking the directory tree. Biome warns "Dereferenced symlink" on a
# dangling symlink even inside an ignored directory, and mbx's `target` link dangles while
# another check is still creating the build directory it points to. Git never lists ignored
# paths, so the link stays out of the checked files, and no check has to wait for another.
# Biome's project scanner still walks ignored directories; biome.jsonc's `!!` includes keep
# it out of build output.
#
# Usage: sh/js/biome.sh [--files=LIST] [BIOME_ARGS...]
# --files=LIST checks only the NUL-separated paths in LIST instead, as sh/dispatch.sh
# passes for a diff; a list Biome's config excludes entirely is not an error.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

list=
args=()
for arg; do
    case "$arg" in
        --files=*) list=${arg#--files=} ;;
        *) args+=("$arg") ;;
    esac
done

files=()
if [[ -n "$list" ]]; then
    while IFS= read -r -d '' file; do files+=("$file"); done <"$list"
    args+=(--no-errors-on-unmatched)
else
    # Tracked files deleted from the working tree are still listed, and Biome errors on them.
    # Filtering in Bash avoids `comm -z`, which BSD `comm` (macOS host toolchains) lacks.
    while IFS= read -r -d '' file; do
        if [[ -e "$file" ]]; then files+=("$file"); fi
    done < <(git ls-files -z --cached --others --exclude-standard)
fi
((${#files[@]})) || exit 0

printf '%s\0' "${files[@]}" | xargs -0 bun biome check --error-on-warnings "${args[@]}"
