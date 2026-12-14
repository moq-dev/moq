#!/usr/bin/env bash
# Nightly prints the route benchmarks' tables; split from route-sweep.sh so each fits its job's hour.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# Release keeps the growth sweeps inside nextest's hang budget; the checks stay on so they still catch what a debug run would.
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true
# One run, so the long growth sweeps share the runner's cores instead of queueing:
# - the multicast router's cost per event, idle and watched prefix traffic, and how its floors grow
# - link traffic with a shared broadcast tree or independent trees for tracks
# - warmth's path joins, asking, advertising, and ranked readers over fixed shapes, 400 churned meshes per arm on three kinds of mesh, and growth over cores, edges per core, drones, and up to 4096 broadcasts.
# The tables are the output, so a passing test prints them too, each as it finishes.
just rs test --profile=sweep -p kixel-net --release --lib --run-ignored only --success-output immediate -E 'test(/^route::tests::(anycast|multicast|multicast_cost|warmth)::benchmark_/)'
