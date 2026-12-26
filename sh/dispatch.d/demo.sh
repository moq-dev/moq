# shellcheck shell=bash disable=SC2154
# Demos with a build of their own.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# The CARLA demo's simulator worker and launchers. Its player is a JS
# package, so that module covers it. Both Python demos type-check against the
# in-tree moq wrapper, so its changes run them too.
module carla '^(demo/carla/sim/|demo/python/|demo/justfile$|py/moq-rs/)' \
    tools='uv'
# The CARLA demo's GPU bridge and the relay-free producer, each a Cargo workspace
# of its own that path-depends on rs/ crates. A crate change does not select
# them: their builds share nothing with the workspace's and mbx cannot store
# them, so each cost the queue over a minute on nearly every rs/ diff. Weekly
# release's `just gate` checks both against rs/.
module carla_bridge '^(\.cargo/config\.toml$|Cargo\.toml$|clippy\.toml$|rust-toolchain\.toml$|demo/carla/bridge/|demo/justfile$)' \
    tools='cargo' compiles='check fix' lane=rust parallel=carla_bridge fix memo
module relay_free_rust '^(\.cargo/config\.toml$|Cargo\.toml$|clippy\.toml$|rust-toolchain\.toml$|demo/justfile$|demo/relay-free/(Cargo\.(toml|lock)$|.*\.rs$|justfile$))' \
    tools='cargo' compiles='check fix' lane=rust parallel=relay_free fix memo
# Run the browser smoke when the demo itself changes; nightly runs it against all packages.
module relay_free_smoke '^(demo/justfile$|demo/relay-free/)' \
    tools='cargo bun uv' lane=rust parallel=relay_free compiles=check

check_carla_bridge() { run just carla bridge-check; }
fix_carla_bridge() { run just carla bridge-fix; }
check_relay_free_rust() { run just relay-free rust-check; }
fix_relay_free_rust() { run just relay-free rust-fix; }
check_relay_free_smoke() { run just relay-free smoke; }
