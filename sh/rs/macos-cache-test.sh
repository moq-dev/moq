#!/usr/bin/env bash
# Run on Apple Silicon with mbx set up and locked dependencies fetched.
# Like cross-cache.sh, use a private store and force only the macro to rebuild.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
scratch=$(mktemp -d)
trap 'find "$scratch" -type d -exec chmod u+w {} + && rm -rf "$scratch"' EXIT
export MBX_CACHE_DIR="$scratch/cache" MBX_REMOTE_URL='' MBX_LEARNED_INCREMENTAL=false
export MBX_SHARED_INCREMENTAL=false MBX_INCREMENTAL=false CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true
home=${CARGO_HOME:-$HOME/.cargo}
store="$MBX_CACHE_DIR/actions"
for run in populate restore; do
    export CARGO_HOME="$scratch/$run/home" CARGO_TARGET_DIR="$scratch/$run/target"
    mkdir -p "$CARGO_HOME/registry"
    ln -s "$home"/registry/{index,cache} "$CARGO_HOME/registry/"
    ln -s "$home"/{config.toml,git} "$CARGO_HOME/"
    (
        unset CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS
        nix develop --command cargo build --locked -p 'registry+https://github.com/rust-lang/crates.io-index#uniffi'
    )
    deps="$CARGO_TARGET_DIR/debug/deps"
    key=$(jq -er '.action.hash' "$deps"/libuniffi_macros-*.dylib.mbx-action)
    if [[ "$run" == populate ]]; then
        original=$key
        rm "$store/action-results/v1/blake3/${key:0:2}/$key"-*.json
    fi
done
[[ "$key" == "$original" ]]
sessions=("$store"/sessions/v1/*.jsonl)
jq -se '
    [ .[] | select(.crate_name == "uniffi_macros") | .outcome.kind ] == ["miss"] and
    [ .[] | select(.crate_name == "uniffi") | .outcome.kind ] == ["hit"]
' "${sessions[-1]}"

# A hit on a downstream crate would skip loading the rebuilt macro.
lib=("$deps"/libuniffi-*.rlib)
rustc --crate-type lib --emit metadata -o "$scratch/check.rmeta" \
    -L "dependency=$deps" --extern "uniffi=${lib[0]}" - <<<'extern crate uniffi;'
