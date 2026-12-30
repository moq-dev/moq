# [XS] Scope quest.toml [land.generated] to standalone_locks failures

## Goal

Scope `quest.toml`'s `[land.generated]` hook (`quest.toml:30-42`) to `standalone_locks` via `on_failure_units`, and ensure `Merge queue / CI` emits the matching unit failure line so unrelated merge-queue drops stop invoking the Nix standalone-lockfile generator while genuine standalone-lockfile failures still regenerate.

## Plan

Verified on `origin/main` and in `kixel-ai/quest` from [#14355](https://github.com/moq-dev/moq/issues/14355):
- `quest.toml:30-42` currently sets `[land.generated]` with `paths` (8 standalone `Cargo.lock` files) and `command = ["nix", "run", ".#land-generated"]` with no `on_failure_units`, so every `failed_checks` merge-queue drop runs the Nix generator sandbox.
- [kixel-ai/quest#2758](https://github.com/kixel-ai/quest/pull/2758) (merged 2026-12-26, already included in `flake.lock`'s `quest` revision `de6dc9702ba7069d47e3e8488f0c14793f36c701`) adds `[land.generated].on_failure_units` and checks every unit extracted by `failedUnits(log)` in `packages/land/src/land-watch-red.ts:135-143`, which parses lines matching `^quest:\s+(?:ran\s+)?([a-zA-Z0-9._:@/-]+)\s+(?:failed\b|\([^)]*,\s*failed\)$)`.
- **Log-format requirement verified on `origin/main`**: `sh/dispatch.d/rust.sh:38,81` defines `standalone_locks` as a shell dispatch module (not a `[tests.*]` task in `quest.toml`), and on GitHub Actions `sh/dispatch.sh:372-374` disables `quest test` (`cached()` is false under `github`) and emits `::error::ci: standalone_locks failed` at `sh/dispatch.sh:774`, not `quest: standalone_locks failed`. Adding `on_failure_units` without emitting the format `failedUnits(log)` parses would cause `quest-land` to extract zero units and skip regeneration even when `standalone_locks` fails.
- **`CHECK_FAIL_FAST=1` lane-cancellation catch verified on `origin/main`**: `.github/workflows/queue-build.yml:60` sets `CHECK_FAIL_FAST: "1"`, and `sh/dispatch.sh:761` cancels all remaining lanes on the first failed lane. When a PR edits `Cargo.toml` and leaves a standalone lock stale, `sh/dispatch.d/demo.sh:15-21` runs `carla_bridge` (and any other standalone `--locked` lanes) in parallel with `standalone_locks`. If a parallel `--locked` lane fails first, `standalone_locks` is cancelled rather than reported failed, so `on_failure_units = ["standalone_locks"]` alone would miss the stale lock and skip regeneration.

Promoted from `0.23.x` to `0.22.0` (2026-12-28, maintainer): ✅ move this unblocked CI-velocity quest to `0.22.0` once `kixel-ai/quest#2758` landed in `flake.lock` so unrelated merge-queue drops stop paying Nix `land-generated` overhead during `0.23` (rejected: holding behind `0.23.0`).

Approach:
1. Verify the final `on_failure_units` schema and log-line parser merged in [kixel-ai/quest#2758](https://github.com/kixel-ai/quest/pull/2758) and present in `flake.lock`'s `quest` revision.
2. Add `on_failure_units = ["standalone_locks"]` (using the exact emitted unit name) to `[land.generated]` in `quest.toml:30-42`.
3. Ensure `standalone_locks` cannot be cancelled by another lane's `--locked` failure under `CHECK_FAIL_FAST=1` (e.g. run `standalone_locks` ahead of parallel standalone-Cargo lanes in `sh/dispatch.sh`, or let `standalone_locks` finish and report before fail-fast cancellation exits, rather than widening `on_failure_units` to `carla_bridge` where unrelated compile/test errors would falsely trigger Nix regeneration).
4. Update `sh/dispatch.sh:774` (or `standalone_locks` in `sh/dispatch.d/rust.sh` / `quest.toml`) so CI failures emit the `quest: <unit> failed` line `quest-land`'s `failedUnits()` parses, and add regression tests (in `sh/dispatch-query.test.py` or `sh/quest-tasks.test.py`) verifying `quest check` on `quest.toml`, the emitted unit line on a `standalone_locks` failure, and that `standalone_locks` still reports under `CHECK_FAIL_FAST=1` when a parallel lane fails.

Public API / wire: none.

## Related

- [Retire .github/workflows/dependabot.yml in favor of quest-land --dependabot](/quest/0.23.x/ci-retire-dependabot-workflow.md) - sibling CI quest and `## Closes` owner for [#14355](https://github.com/moq-dev/moq/issues/14355)
