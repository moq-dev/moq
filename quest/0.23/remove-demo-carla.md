# [S] Move and remove demo/carla from moq in 0.23

## Goal

Remove `demo/carla/` (~19.2k LOC robotics teleoperation demo, bridge, sim, web UI, standalone `demo/carla/bridge/Cargo.lock`, and CI/dispatch/Nix hooks) from `moq` once its sources and hosted demo deploy are owned by `moq-dev/carla`, ending its workspace/lockfile churn and aligning the repository with `AGENTS.md` (*"Ask before work a large live-media platform would not use (robotics...)"*).

Non-goals: porting `demo/carla` into `moq-dev/carla` from this PR (cross-repository work lives in `moq-dev/carla` first), or touching `demo/web` or `demo/boy`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14433` and freeze `demo/carla` in-repo during `0.22` (`/quest/0.22.0/revert-carla-telemetry.md`), then move and delete `demo/carla` from `moq` in `0.23` (rejected: immediate deletion before `moq-dev/carla` takes ownership; keeping `demo/carla` active in `moq`).

Steps (once `moq-dev/carla` owns the moved bridge/sim/web sources and demo deploy):

1. Delete `demo/carla/` in full (matching `#14383`'s deletion of `demo/relay-free`).
2. Remove `demo/carla` references from `justfile`, `quest.toml` (`[land.generated]`, `[tests.js-doc]`), `sh/dispatch.d/`, `sh/quest-tasks.test.py`, `package.json` workspaces / `bun.lock`, `pyproject.toml` / `uv.lock`, `flake.nix` / `nix/`, `.github/workflows/`, and `README.md` (pointing the hosted CARLA link at `moq-dev/carla` if still hosted).
3. Update or retire any remaining `quest/` references (`quest/0.22.0/release/demos-deploy.md`, `quest/parked/carla-bridge.md`, `quest/0.24/gpu-ci.md`).

Validation:

- Run `just gh test`, `quest check --base origin/main`, and `quest gate just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/carla: copy `demo/carla/` (bridge, sim, web, and hosted demo deployment) into `moq-dev/carla` and verify it builds against published `moq` crates/packages before deleting it here

## Related

- [Revert #14433 (CARLA telemetry singleton) and freeze demo/carla in-repo](/quest/0.22.0/revert-carla-telemetry.md) - freezes `demo/carla` during `0.22`
- [CARLA bridge H.265 and AMD Vulkan support](/quest/parked/carla-bridge.md) - retire or migrate to `moq-dev/carla` once deleted here
