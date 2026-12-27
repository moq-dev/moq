# [S] Move and remove demo/carla from moq in 0.23

## Goal

Remove `demo/carla/` (~19.2k LOC robotics teleoperation demo, bridge, sim, web UI, standalone `demo/carla/bridge/Cargo.lock`, and CI/dispatch/Nix hooks) from `moq` once its sources and hosted demo deploy are owned by `moq-dev/demos`, ending its workspace/lockfile churn.

Non-goals: porting `demo/carla` into `moq-dev/demos` from this PR (cross-repository work lives in `moq-dev/demos` first), or touching `demo/web`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14433` and freeze `demo/carla` in-repo during `0.22` ([#14596](https://github.com/moq-dev/moq/pull/14596)), then move and delete `demo/carla` from `moq` in `0.23` (rejected: immediate deletion before the destination repo takes ownership; keeping `demo/carla` active in `moq`).

Amended 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ target a unified `moq-dev/demos` repository for all app demos (`demo/carla`, `demo/boy` + `rs/moq-boy`, and `demo/world` + `rs/moq-world`, superseding `moq-dev/carla` as the destination), keeping only minimal `demo/web` in `moq-dev/moq`.

Steps (once `moq-dev/demos` owns the moved bridge/sim/web sources and demo deploy):

1. Delete `demo/carla/` in full (matching `#14383`'s deletion of `demo/relay-free`).
2. Remove `demo/carla` references from `justfile`, `quest.toml` (`[land.generated]`, `[tests.js-doc]`), `sh/dispatch.d/`, `sh/quest-tasks.test.py`, `package.json` workspaces / `bun.lock`, `pyproject.toml` / `uv.lock`, `flake.nix` / `nix/`, `.github/workflows/`, and `README.md` (pointing the hosted CARLA link at `moq-dev/demos` if still hosted).
3. Update or retire any remaining `quest/` references (`quest/0.22.0/release/demos-deploy.md`, `quest/parked/carla-bridge.md`, `quest/0.24/gpu-ci.md`, `quest/0.24/web-latency-lab-and-compose.md`).

Validation:

- Run `just gh test`, `quest check --base origin/main`, and `quest gate just ci`.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): create `moq-dev/demos`, copy `demo/carla/` (bridge, sim, web, and hosted demo deployment, alongside `demo/boy` + `rs/moq-boy` and `demo/world` + `rs/moq-world`) into `moq-dev/demos`, and verify it builds against published `moq` crates/packages before deleting it here

## Related

- [Move and remove demo/boy and demo/world from moq in 0.23](/quest/0.23/remove-demo-boy.md) - sibling demo removal targeting the same `moq-dev/demos` repository
- [CARLA bridge H.265 and AMD Vulkan support](/quest/parked/carla-bridge.md) - retire or migrate to `moq-dev/demos` once deleted here
