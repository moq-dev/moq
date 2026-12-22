#!/usr/bin/env bash
# `swole bench [BASE] [OPTIONS] [-- CARGO ARGS]` under the host's benchmark lock. Without
# Cargo arguments it times every bench target, on both sides with a base (bench/targets.py).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# swole takes the base as its first argument, before any option.
base=()
if [[ $# -gt 0 && $1 != -* ]]; then
    base=("$1")
    # The base as swole can pair it, with this tree's swole in place of another.
    pair=$(cd "$root" && python3 bench/swole_base.py commit "$1")
    if [[ $pair != "$(git -C "$root" rev-parse "$1^{commit}")" ]]; then
        echo "bench: pairing with $pair, which is $1 with this tree's swole" >&2
        set -- "$pair" "${@:2}"
    fi
fi
bench=("$root/bench/lock.sh" nix run "$root#swole" -- bench "$@")

cargo=false
for arg in "$@"; do
    if [[ $arg == -- ]]; then
        cargo=true
    elif [[ $cargo == true ]]; then
        # A Cargo argument after `--` selects for itself.
        exec "${bench[@]}"
    fi
done

# Captured first, so a failure stops the run instead of leaving the selection empty.
selected=$(python3 "$root/bench/targets.py" ${base[@]+"${base[@]}"})
mapfile -t selection <<<"$selected"
[[ $cargo == true ]] || bench+=(--)
exec "${bench[@]}" "${selection[@]}"
