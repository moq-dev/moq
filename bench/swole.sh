#!/usr/bin/env bash
# `swole bench [BASE] [-- CARGO ARGS]` under the host's benchmark lock. Without Cargo
# arguments it times every bench target in the workspace with the features each requires,
# since Cargo's defaults leave out members outside `default-members` (moq-gst) and every
# target behind `required-features` (most of moq-net's).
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

metadata=$(cd "$root" && cargo metadata --locked --format-version 1 --no-deps)
# By name rather than `--benches`, which also builds every library's unit tests.
mapfile -t benches < <(jq -r '[.packages[].targets[] | select(any(.kind[]; . == "bench")) | .name]
    | unique[] | ("--bench", .)' <<<"$metadata")
features=$(jq -r '[.packages[] as $package | $package.targets[]
    | select(any(.kind[]; . == "bench"))
    | (.["required-features"] // [])[] | "\($package.name)/\(.)"] | unique | join(",")' <<<"$metadata")
[[ $cargo == true ]] || args+=(--)
args+=(--workspace "${benches[@]}" --features "$features")
exec "$root/bench/lock.sh" nix run --inputs-from "$root" swole -- bench "${args[@]}"
