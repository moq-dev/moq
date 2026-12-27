# shellcheck shell=bash disable=SC2154
# Demos with a build of their own.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# The CARLA demo's simulator worker and launchers. Its player is a JS
# package, so that module covers it. Both Python demos type-check against the
# in-tree moq wrapper, so its changes run them too.
module carla '^(demo/carla/sim/|demo/python/|demo/justfile$|py/moq-rs/)' \
    tools='uv'
# The CARLA GPU bridge has its own Cargo workspace and depends on rs/ crates.
# Rebuilding it on every rs/ change cost the queue over a minute because mbx
# cannot cache it. The weekly release checks it against rs/ with `just gate`.
module carla_bridge '^(\.cargo/config\.toml$|Cargo\.toml$|clippy\.toml$|rust-toolchain\.toml$|demo/carla/bridge/|demo/justfile$)' \
    tools='cargo' compiles='check fix' lane=rust parallel=carla_bridge fix memo

check_carla_bridge() { run just carla bridge-check; }
fix_carla_bridge() { run just carla bridge-fix; }
