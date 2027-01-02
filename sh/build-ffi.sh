#!/usr/bin/env bash
# Run .cargo/config.toml's `build-ffi` alias with its arguments spelled out, plus any given here.
#
# mbx expands no alias while a Cargo config has an `include`, as ours does for macOS's profiles.
# It hands `cargo build-ffi` to Cargo uncached and prints nothing, so a script builds through here
# (CMake, in cpp/moq/cmake/moq-ffi.cmake). The arguments are the alias's own, so both build, and
# find fresh, the same artifacts.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
alias=$(sed -n 's/^build-ffi = "\(build [^"]*\)"[[:space:]]*$/\1/p' .cargo/config.toml)
if [[ -z "$alias" ]]; then
    echo "$0: no build-ffi alias string in .cargo/config.toml" >&2
    exit 1
fi
read -ra args <<<"$alias"
exec cargo "${args[@]}" "$@"
