#!/usr/bin/env bash
# Regenerate rs/Cargo.nix, the per-crate Nix build plan (nix/crates.nix), from
# Cargo.lock and the workspace manifests. With --check, fail instead when the
# committed plan is stale.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

check=
case "${1:-}" in
    --check) check=1 ;;
    "") ;;
    *)
        echo "usage: $0 [--check]" >&2
        exit 2
        ;;
esac

crate2nix="$(nix build --no-link --print-out-paths --inputs-from . nixpkgs#crate2nix)/bin/crate2nix"

plan=rs/Cargo.nix
hashes=rs/crate-hashes.json
if [[ -n "$check" ]]; then
    # Beside rs/Cargo.nix, so its relative crate paths match, and ignored
    # (.gitignore), so no parallel lane's formatter lists it.
    mkdir -p .tmp
    plan=$(mktemp rs/.Cargo-check.XXXXXX.nix)
    hashes=$(mktemp .tmp/crate-hashes.XXXXXX.json)
    trap 'rm -f "$plan" "$hashes"' EXIT
    cp rs/crate-hashes.json "$hashes"
fi

# Quiet unless it fails: it warns about every crate the uniffi fork shadows.
if ! log=$("$crate2nix" generate -f Cargo.toml -o "$plan" -h "$hashes" 2>&1); then
    printf '%s\n' "$log" >&2
    exit 1
fi
nixfmt "$plan"

if [[ -n "$check" ]]; then
    # The header records the command, which names the scratch paths.
    sed -i "2s|$plan|rs/Cargo.nix|; 2s|$hashes|rs/crate-hashes.json|" "$plan"
    if ! diff -q rs/Cargo.nix "$plan" >/dev/null || ! diff -q rs/crate-hashes.json "$hashes" >/dev/null; then
        echo "error: rs/Cargo.nix is stale for Cargo.lock and the manifests; run \`just rs cargo-nix\`" >&2
        exit 1
    fi
fi
