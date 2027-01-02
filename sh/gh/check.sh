#!/usr/bin/env bash
# Run the checks sh/gh/check.txt lists, or only those of each GROUP, at once, and fail if any does.
# Usage: sh/gh/check.sh [GROUP...]
# It compiles no Rust, so a diff of docs or quests needs no Cargo build.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash sh/local.sh bash sh/gh/check.sh "$@"
fi
# shellcheck source=sh/workers.sh
source sh/workers.sh

list=sh/gh/check.txt
for group; do
    GROUP="$group" awk 'NF > 1 && $1 !~ /^#/ && $1 == ENVIRON["GROUP"] { found=1 } END { exit !found }' "$list" || {
        echo "error: no check in $list is in group '$group'" >&2
        exit 2
    }
done
workers=${CHECK_TOOLING_JOBS:-$(moq_workers)}
# A command is words, without quoting, so an unquoted expansion splits it.
# shellcheck disable=SC2016
while read -r group command || [[ -n "$group" ]]; do
    [[ "$group" != \#* ]] || continue
    if (($# == 0)) || [[ " $* " == *" $group "* ]]; then printf '%s\0' "$command"; fi
done <"$list" | xargs -0 -n 1 -P "$workers" bash -fc '$1 || { echo "gh check: failed: $1" >&2; exit 1; }' _
