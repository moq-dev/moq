#!/usr/bin/env bash
# Weekly release sweeps fresh meshes, and Nightly a tenth as many; the printed settings regenerate a failing case, though
# std hash order may still run it in another order.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

MOQ_ROUTE_SEED=${MOQ_ROUTE_SEED:-$(python3 -c 'import secrets; print(secrets.randbits(31))')}
MOQ_ROUTE_CASES=${MOQ_ROUTE_CASES:-500}
heavy_cases=$(((MOQ_ROUTE_CASES + 19) / 20))
export MOQ_ROUTE_SEED MOQ_ROUTE_CASES
echo "Route sweep: MOQ_ROUTE_SEED=$MOQ_ROUTE_SEED MOQ_ROUTE_CASES=$MOQ_ROUTE_CASES heavy_cases=$heavy_cases"
# Release keeps the sweep inside nextest's hang budget; the checks stay on so it still catches what a debug run would.
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
just rs test --profile=sweep -p moq-net --release --features async --test integration -E 'test(/^mesh_sweep::seeded_meshes_hold_the_route_rules::/) | test(/^mesh_withdraw::random_meshes_retract_once::/)'
MOQ_ROUTE_CASES="$heavy_cases" just rs test --profile=sweep -p moq-net --release --features async --test integration -E 'test(/^route_audit::failures::failures_at_one_instant::seeded$/) | test(/^catalog_churn::catalog_churn_lite_0[67]$/)'
# Check prefix anycast on the same seed range, then the multicast failures at 32 relays and small-mesh delivery orders.
# The route benchmarks run from route-bench.sh instead, in a Weekly job of their own.
just rs test --profile=sweep -p kixel-net --release --lib --run-ignored only -E 'test(/^route::tests::(anycast::sweep_|multicast::sweep_|multicast_search::)/)'
