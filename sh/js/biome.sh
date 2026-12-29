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
check=false
args=()
for arg; do
    case "$arg" in
        --ratchets) check=true ;;
        --files=*) list=${arg#--files=} ;;
        *) args+=("$arg") ;;
    esac
done

files=()
ratchet=false
if [[ -n "$list" ]]; then
    while IFS= read -r -d '' file; do
        files+=("$file")
        [[ "$file" =~ \.([mc]?[jt]sx?|vue)$ || "$file" =~ ^(\./)?js/common/[^/]*\.allow$ ]] && ratchet=true
    done <"$list"
    args+=(--no-errors-on-unmatched)
else
    ratchet=true
    # Tracked files deleted from the working tree are still listed, and Biome errors on them.
    # Filtering in Bash avoids `comm -z`, which BSD `comm` (macOS host toolchains) lacks.
    while IFS= read -r -d '' file; do
        if [[ -e "$file" ]]; then files+=("$file"); fi
    done < <(git ls-files -z --cached --others --exclude-standard)
fi
((${#files[@]})) || exit 0

biome_command=(biome)
if [[ -z ${IN_MOQ_DEV_SHELL:-} && -z ${IN_MOQ_NARROW_SHELL:-} ]] || ! command -v biome >/dev/null; then
    biome_command=(bun biome)
    uv run --no-project python sh/js/install.py frozen --no-scripts
fi
if $check; then
    if $ratchet || [[ ${biome_command[0]} == bun ]]; then
        uv run --no-project python sh/js/install.py frozen --no-scripts
    fi
    if $ratchet; then
        bun js/common/no-double-cast.ts
        bun js/common/no-polling-interval.ts
    fi
fi
printf '%s\0' "${files[@]}" | xargs -0 "${biome_command[@]}" check --error-on-warnings "${args[@]}"
