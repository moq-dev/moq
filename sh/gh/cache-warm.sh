#!/usr/bin/env bash
# Whether cache.yml's warm job should run for this event, written as `warm=true|false` to
# GITHUB_OUTPUT. A push warms only when it changed what warm builds or publishes: the dev shell
# (flake.nix, flake.lock, and what nix/ imports), @moq/libav (js/libav/), and the job's own
# machinery. Crate sources are no input: the runtime job publishes those on every push.
#
# The gate only saves work, so whatever it cannot decide (a dispatch, a push whose base GitHub
# cannot compare) warms.
set -euo pipefail

: "${EVENT:?not set}" "${REPO:?not set}" "${BEFORE:?not set}" "${SHA:?not set}" "${GITHUB_OUTPUT:?not set}"

warm=true
if [ "$EVENT" = push ]; then
    if files=$(gh api --paginate "repos/$REPO/compare/$BEFORE...$SHA" --jq '.files[].filename'); then
        grep -Eq '^(flake\.(nix|lock)$|nix/|js/libav/|infra/nix/|sh/gh/cache(-warm)?\.sh$|\.github/(workflows/cache\.yml$|actions/(nix|just)/|justfile$))' <<<"$files" || warm=false
    else
        echo "::warning::could not compare $BEFORE...$SHA; warming"
    fi
fi
echo "warm=$warm" >>"$GITHUB_OUTPUT"
