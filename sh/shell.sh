#!/usr/bin/env bash
# Lint or format every tracked shell script: sh/shell.sh check|fix [--files=LIST]
# --files=LIST considers only the NUL-separated paths in LIST instead, as
# sh/dispatch.sh passes for a diff; shfmt still decides which are scripts.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

# Nix reports the bare version, upstream releases prefix it with v.
pinned=3.14.1
version=$(shfmt --version)
format=true
if [[ "${version#v}" != "$pinned" ]]; then
    if [[ -n "${CI_STRICT:-}" ]]; then
        echo "shfmt: expected $pinned, found $version" >&2
        exit 1
    fi
    echo "shfmt: expected $pinned, found $version, skipping formatting" >&2
    format=false
fi

action=${1:-}
list=
case "${2:-}" in
    --files=*) list=${2#--files=} ;;
    "") ;;
    *) action= ;;
esac

# Ask shfmt about the files git lists, tracked and new but not ignored, rather than walking the
# tree, which races any tool creating and removing untracked directories, such
# as a concurrent `bun install` under node_modules.
tracked() {
    if [[ -n "$list" ]]; then
        cat -- "$list"
    else
        git ls-files -z --cached --others --exclude-standard
    fi | while IFS= read -r -d '' file; do
        # Skip a tracked file deleted from the worktree.
        [[ ! -f "$file" ]] || printf '%s\0' "$file"
    done
}

# Leave room for Windows quoting and the executable path under the 32,767-character limit.
batch=(xargs -0 -r -s 16384)
scripts=()
while IFS= read -r -d '' file; do
    scripts+=("$file")
done < <(tracked | "${batch[@]}" shfmt -f=0 --)
# A failed listing would lint a partial set and pass or fail on the wrong files.
wait "$!"
((${#scripts[@]})) || exit 0

case "$action" in
    check)
        if "$format"; then
            printf '%s\0' "${scripts[@]}" | "${batch[@]}" shfmt --diff --
        fi
        # Without `-x`, shellcheck follows a `source` only to a file in the same invocation,
        # so a script sourcing one from another batch would fail with SC1091.
        cpus=$(getconf _NPROCESSORS_ONLN)
        ((cpus <= 8)) || cpus=8
        printf '%s\0' "${scripts[@]}" | "${batch[@]}" -n 16 -P "$cpus" shellcheck -x --
        ;;
    fix)
        if "$format"; then
            printf '%s\0' "${scripts[@]}" | "${batch[@]}" shfmt --write --
        fi
        ;;
    *)
        echo "usage: sh/shell.sh check|fix [--files=LIST]" >&2
        exit 2
        ;;
esac
