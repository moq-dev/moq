#!/usr/bin/env bash
# Publish what CI builds to run checks: every dev shell's build closure,
# including its build-time inputs, the benchmark runner and @moq/libav.
set -euo pipefail

: "${NIX_SIGNING_KEY:?not set; the job needs the cache-write Environment}"
: "${AWS_ACCESS_KEY_ID:?not set}"
: "${AWS_SECRET_ACCESS_KEY:?not set}"

roots=$(mktemp -d)
trap 'rm -rf "$roots"' EXIT

# The profile captures the build-time inputs that nix develop needs.
system=$(nix eval --impure --raw --expr builtins.currentSystem)
shells=$(nix eval --raw ".#devShells.$system" --apply 'shells: builtins.concatStringsSep "\n" (builtins.attrNames shells)')
profiles=()
while IFS= read -r shell; do
    profile="$roots/devshell-$shell"
    nix develop ".#$shell" --profile "$profile" --command true
    profiles+=("$profile")
done <<<"$shells"
just infra nix push nix-ci-moq-dev "${profiles[@]}"

# `bun install` builds @moq/libav outside the dev shell (js/libav/build.ts).
# The package copies the wasm build's files rather than referencing them, so
# the wasm build goes up separately: a change to the package alone (a version
# bump, README or index.d.ts) still substitutes the ffmpeg compile. With the
# sources here too, a PR that changes the wasm build never downloads from the
# upstream mirrors.
tools=(.#moq-libav .#moq-libav.wasm .#moq-libav.sources)
# Instructions counts on x86_64 Linux and the weekly benchmarks time on ARM Linux.
if [[ $system == *-linux ]]; then
    tools+=(.#swole .#visqol)
fi
nix build "${tools[@]}" --out-link "$roots/tools"
just infra nix push nix-ci-moq-dev "$roots"/tools*

# `nix copy` skipped paths already uploaded, possibly weeks ago, so restart
# their age now, while this commit is the newest Smoke may pin.
just infra nix roots nix-ci-moq-dev "${GITHUB_SHA:?not set}" "dev-$system" "${profiles[@]}" "$roots"/tools*
just infra nix refresh nix-ci-moq-dev "$GITHUB_SHA" "dev-$system"
