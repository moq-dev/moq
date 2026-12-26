#!/usr/bin/env bash
# Run comma-separated `just` recipes on one CI runner, each even when an earlier one fails, then
# fail naming those that did: recipes.sh "rs doctest --workspace, rs multicast"
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../checks.sh
source "$(dirname "${BASH_SOURCE[0]}")/../checks.sh"

if [[ $# != 1 || -z "$1" ]]; then
    echo "usage: $0 RECIPE[, RECIPE]..." >&2
    exit 2
fi

IFS=, read -ra recipes <<<"$1"
for recipe in "${recipes[@]}"; do
    read -ra words <<<"$recipe"
    run just "${words[@]}"
done
finish
