#!/usr/bin/env bash
# `swole bench [BASE] [OPTIONS] [-- CARGO ARGS]` under the host's benchmark lock. Without
# Cargo arguments it times every bench target, on both sides with a base (bench/targets.py).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
args=("$@")

cargo=false
for arg in "$@"; do
    if [[ $arg == -- ]]; then
        cargo=true
    elif [[ $cargo == true ]]; then
        # A Cargo argument after `--` selects for itself.
        exec "$root/bench/lock.sh" nix run --inputs-from "$root" swole -- bench "${args[@]}"
    fi
done

# swole takes the base as its first argument, before any option.
base=()
if [[ $# -gt 0 && $1 != -* ]]; then
    base=("$1")
fi
# Captured first, so a failure stops the run instead of leaving the selection empty.
selected=$(python3 "$root/bench/targets.py" ${base[@]+"${base[@]}"})
mapfile -t selection <<<"$selected"
[[ $cargo == true ]] || args+=(--)
exec "$root/bench/lock.sh" nix run --inputs-from "$root" swole -- bench "${args[@]}" "${selection[@]}"
