# shellcheck shell=bash disable=SC2154
# The Rattle crates, whose proofs `snek` checks.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

module rattle '^(snek\.toml$|rattle/)' \
    tools='snek jq' flake=rattle2

check_rattle() { run bash sh/local.sh just rattle; }
