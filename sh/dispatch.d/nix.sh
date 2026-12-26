# shellcheck shell=bash disable=SC2154
# The flake, the per-crate Nix build, and Nix sources.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# rs/Cargo.nix records each crate's dependencies, features, and targets,
# read from the manifests, the lockfile, and the files cargo discovers targets
# from. The pinned crate2nix comes from flake.lock.
module cargo_nix '((^|/)(Cargo\.(toml|lock)|build\.rs)$|^rs/.*/src/(lib\.rs|main\.rs|bin/)|^rs/(Cargo\.nix|crate-hashes\.json)$|^sh/rs/cargo-nix\.sh$|^flake\.lock$)' \
    tools='nix nixfmt cargo' fix
# Rust source is compiled below. Nix reads Cargo metadata, packaging inputs,
# and its own modules and test helpers; those still gate the full flake.
module flake '(^\.cargo/|^rs/.*\.(toml|txt|ptx|spv|in)$|^Cargo\.(toml|lock)$|^rust-toolchain\.toml$|^flake\.lock$|^nix/|\.nix$)' \
    tools='nix' flake=swole
module nix '\.nix$' \
    tools='nixfmt' fix full='^flake\.lock$'

check_cargo_nix() { run just rs cargo-nix --check; }
fix_cargo_nix() { run just rs cargo-nix; }
# Full build logs name a failing check; Nix otherwise keeps only the last 25 lines.
check_flake() { run bash sh/local.sh nix flake check --print-build-logs; }
check_nix() {
    files nix '*.nix'
    [[ ! -s "$listed" ]] || run xargs -0 nixfmt --check <"$listed"
}
fix_nix() {
    files nix '*.nix'
    [[ ! -s "$listed" ]] || run xargs -0 nixfmt <"$listed"
}
