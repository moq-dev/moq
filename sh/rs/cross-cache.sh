#!/usr/bin/env bash
# Linux regression probe for cross-lint.sh. Run in the dev shell with mbx
# set up and the locked dependencies already fetched.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
scratch=$(mktemp -d)
trap 'find "$scratch" -type d -exec chmod u+w {} + && rm -rf "$scratch"' EXIT

# Simulate eviction in a private store. Never read or write the shared cache.
export MBX_CACHE_DIR="$scratch/cache" MBX_REMOTE_URL='' MBX_LEARNED_INCREMENTAL=false
export MBX_SHARED_INCREMENTAL=false MBX_INCREMENTAL=false CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true
home=${CARGO_HOME:-$HOME/.cargo}
store="$MBX_CACHE_DIR/actions"
for run in populate restore; do
    # Share downloads but unpack sources under different absolute paths.
    export CARGO_HOME="$scratch/$run/home" CARGO_TARGET_DIR="$scratch/$run/target"
    mkdir -p "$CARGO_HOME/registry"
    ln -s "$home"/registry/{index,cache} "$CARGO_HOME/registry/"
    ln -s "$home"/{config.toml,git} "$CARGO_HOME/"
    sh/rs/cross-lint.sh --package moq-msf --lib
    cross="$CARGO_TARGET_DIR/cross"
    if [[ "$run" == populate ]]; then
        key=$(jq -er '.action.hash' "$cross"/debug/deps/libserde_derive-*.so.mbx-action)
        rm "$store/action-results/v1/blake3/${key:0:2}/$key"-*.json
    fi
done

mbx explain --last
sessions=("$store"/sessions/v1/*.jsonl)
jq -se '
    [ .[] | select(.crate_name == "serde_derive") | .outcome.kind ] == ["miss"] and
    [ .[] | select(.crate_name == "serde") | .outcome.kind ] == ["hit", "hit"]
' "${sessions[-1]}"

# A cache hit on moq-msf itself can hide an unloadable dependency.
# Root the toolchain so a store collection cannot delete it mid-run.
sysroot=$(nix build --out-link "$CARGO_TARGET_DIR/nix-rust-cross" --print-out-paths .#rust-cross)
for target in aarch64-apple-darwin x86_64-pc-windows-msvc; do
    deps="$cross/$target/debug/deps"
    serde=("$deps"/libserde-*.rmeta)
    "$sysroot/bin/rustc" --target "$target" --crate-type lib --emit metadata -o "$scratch/$target.rmeta" \
        -L "dependency=$deps" -L "dependency=$cross/debug/deps" --extern "serde=${serde[0]}" \
        - <<<'extern crate serde;'
done
