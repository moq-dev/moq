#!/usr/bin/env bash
# Regenerate rs/Cargo.nix, the per-crate Nix build plan (nix/crates.nix), from
# Cargo.lock and the workspace manifests.
#
# --check  fail instead when the committed plan or a git source hash is stale.
# --land   regenerate rs/Cargo.nix alone, for `quest land` (quest.toml's
#          [land.generated]): fail when Cargo.lock, rs/crate-hashes.json, or
#          the Hakari workspace-hack would change, since those carry upgrade
#          intent or need a verified git revision and stay with the author.
#          crate2nix runs `cargo metadata --locked`, which fails on a stale
#          Cargo.lock in every mode.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

mode=fix
case "${1:-}" in
    --check) mode=check ;;
    --land) mode=land ;;
    "") ;;
    *)
        echo "usage: $0 [--check|--land]" >&2
        exit 2
        ;;
esac

# crate2nix keys rs/crate-hashes.json by the locked source URL, so a short or
# branch pin keeps the old hash after the pinned commit moves. Pin every git
# dependency, transitive ones included, to a full commit.
if unpinned=$(grep '^source = "git+' Cargo.lock | grep -Ev '[?&]rev=[0-9a-f]{40}#'); then
    printf '%s\n' "$unpinned" >&2
    echo "error: Cargo.lock has git sources without a full 40-character \`rev\`; pin each git dependency to its full commit" >&2
    exit 1
fi

# The land app (flake.nix) bundles crate2nix; otherwise build the flake's pin.
crate2nix="${CRATE2NIX:-$(nix build --no-link --print-out-paths --inputs-from . nixpkgs#crate2nix)/bin/crate2nix}"

if [[ "$mode" == land ]]; then
    # Hakari's own metadata query would quietly rewrite a stale lock.
    if ! cargo metadata --locked --format-version 1 >/dev/null; then
        echo "error: Cargo.lock is stale for the manifests; commit the updated lock" >&2
        exit 1
    fi
    # Before regenerating, so a stale workspace-hack fails fast.
    if ! cargo hakari generate --diff >&2; then
        echo "error: the Hakari workspace-hack is stale; run \`cargo hakari generate\`" >&2
        exit 1
    fi
fi

# Scratch copies, so a failed pass leaves the tree as it was. The plan sits
# beside rs/Cargo.nix, so its relative crate paths match; both are ignored
# (.gitignore), so no parallel lane's formatter lists them.
mkdir -p .tmp
trap 'rm -f "${plan:-}" "${hashes:-}"' EXIT
plan=$(mktemp rs/.Cargo-check.XXXXXX.nix)
hashes=$(mktemp .tmp/crate-hashes.XXXXXX.json)
if [[ "$mode" == land ]]; then
    cp rs/crate-hashes.json "$hashes"
else
    # crate2nix never refetches a source whose URL, or crate name and version,
    # already has a hash, so a new revision would keep the old one. Start empty
    # to fetch every git source.
    printf '{}' >"$hashes"
fi

# Quiet unless it fails: it warns about every crate the uniffi fork shadows.
if ! log=$("$crate2nix" generate -f Cargo.toml -o "$plan" -h "$hashes" 2>&1); then
    printf '%s\n' "$log" >&2
    exit 1
fi
nixfmt "$plan"
# The header records the command, which names the scratch paths.
sed -i "2s|$plan|rs/Cargo.nix|; 2s|$hashes|rs/crate-hashes.json|" "$plan"

if [[ "$mode" != fix ]] && ! diff -q rs/crate-hashes.json "$hashes" >/dev/null; then
    if [[ "$mode" == land ]]; then
        echo "error: rs/crate-hashes.json would change; run \`just rs cargo-nix\` and verify the new git revision" >&2
    else
        echo "error: rs/crate-hashes.json does not match the git sources in Cargo.lock; run \`just rs cargo-nix\`" >&2
    fi
    exit 1
fi
case "$mode" in
    fix)
        cat "$plan" >rs/Cargo.nix
        cat "$hashes" >rs/crate-hashes.json
        ;;
    check)
        if ! diff -q rs/Cargo.nix "$plan" >/dev/null; then
            echo "error: rs/Cargo.nix is stale for Cargo.lock and the manifests; run \`just rs cargo-nix\`" >&2
            exit 1
        fi
        ;;
    land) cat "$plan" >rs/Cargo.nix ;;
esac
