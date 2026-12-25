# [M] Move nightly release dry-runs and sizes to weekly, and schedule cache.yml daily

## Goal

Move the 12 daily release dry-run workflows out of daily `.github/workflows/nightly.yml` into a dedicated weekly release-checks caller (`.github/workflows/weekly-release.yml`, separate from signal-only `weekly.yml`, matching the `nightly.yml`/`nightly-signal.yml` split) with chained `sizes.yml` retargeted to it, and switch `.github/workflows/cache.yml` from `push: [main]` on `rs/**` to a daily `06:00 UTC` schedule plus `workflow_dispatch`.

Non-goals: removing any release target, skipping release dry-runs on release candidates, changing `cache-warm.yml` (which already filters on flake/libav inputs), or changing `release-nix.yml`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`):

- ✅ Move all 12 release dry-runs (`release-js`, `release-py-ffi`, `release-swift-lib`, `release-shared-ffi`, `release-libmoq`, `release-cpp`, `release-c`, `release-moq-relay`, `release-moq-cli`, `release-moq-gst`, `release-docker`, `release-moq-sh`) and `sizes.yml` from daily Nightly to Weekly + release candidates (via a dedicated strictly-green `weekly-release.yml` caller until `release-checks.yml` lands; rejected: keeping Linux dry-runs daily; keeping all 12 daily). Baseline from run `51604982895` + `51619841253`: 671.4 m/day (~4,700 m/wk, including ~1,435 macOS m/wk); saves ~4,028 job-min/wk (~1,230 macOS m/wk).
- ✅ Switch `.github/workflows/cache.yml` to a daily `06:00 UTC` schedule (two hours before `smoke.yml`'s `08:00 UTC` `nix` job) plus `workflow_dispatch` (rejected: keeping `push: [main]` with test exclusions/debouncing; keeping current `push: [main]` trigger from [moq-dev/moq#11296](https://github.com/moq-dev/moq/pull/11296) and [moq-dev/moq#13451](https://github.com/moq-dev/moq/pull/13451)). Baseline: ~25 m/push across x86_64 + arm64 on every `rs/**` push (~2,800–3,500+ m/wk, plus B2 `503 SlowDown` storms).

Implementation notes:

1. **Dedicated `weekly-release.yml` caller, `sizes.yml`, and pre-cut release instructions (in the same PR)**:
   - Create (or append to, if [nightly-dedup-and-suites](/quest/0.22.0/ci-trim/nightly-dedup-and-suites.md) landed first) `.github/workflows/weekly-release.yml` (`name: Weekly release`), a thin weekly (`schedule` + `workflow_dispatch`) caller strictly for weekly release-check members, separate from signal-only `.github/workflows/weekly.yml` (mirroring the existing `nightly.yml` vs `nightly-signal.yml` split in [nightly-batch](/quest/0.24/nightly-batch.md)). Signal-only suites (fuzz, TLA+, `quic-interop`, coverage, audits, benches) stay in `weekly.yml` so they never gate release cuts or inflate candidate dispatch time.
   - Move the 12 `release-*` jobs directly from `.github/workflows/nightly.yml` (lines 173-266) into `.github/workflows/weekly-release.yml` (keep them as direct jobs of `weekly-release.yml`, not inside an intermediate reusable workflow, so job names retain their exact first segment `Release FFI`, `Release Py FFI`, `libmoq`, `Release C`, `moq-relay`, `moq-cli` that `.github/workflows/sizes.yml:50-54` matches via `split(" / ")[0]`).
   - Retarget `.github/workflows/sizes.yml`'s `workflow_run` trigger from `Nightly` to `Weekly release` (and update its fallback `gh run list --workflow` lookup from `nightly.yml` to `weekly-release.yml`), keeping `benchmark-site` in `.github/workflows/suite-weekly.yml` reading the latest `bench-size` artifact. Because `sizes.yml` is a separate `on: workflow_run: types: [completed]` workflow that runs asynchronously after `Weekly release` finishes (consuming its 6 dry-run artifacts per `sizes.yml:50-54`), it stays signal-only and never runs inside `weekly-release.yml` or gates a release cut, matching how it listens to `Nightly` today.
   - Register `Weekly release` in `.github/workflows/alert.yml` and `sh/gh/alert.test.ts` (matching `Nightly`'s alert policy), and verify `sh/gh/alert.sh check-coverage` passes.
   - **In the same PR that moves jobs out of `nightly.yml`**, update `RELEASE.md:22` and `quest/0.22.0/release/cut.md` so a release cut requires a passing `Weekly release` run (dispatched at the candidate SHA if not already run there) alongside `Nightly`, `TS`, and `Video` until [release-checks](/quest/0.24/release-checks.md) lands `release-checks.yml`, explicitly noting that signal-only `Weekly` runs never gate a cut.
2. **`cache.yml` & `just gh cache-rev`**:
   - Replace `on.push` in `.github/workflows/cache.yml` with `schedule: [{ cron: "0 6 * * *" }]` and `workflow_dispatch:`.
   - Update `cache-rev` in `.github/justfile` (currently queries `workflows/cache.yml/runs?branch=main&event=push`) so it accepts `schedule` and `workflow_dispatch` runs on `main` as well, preventing `smoke.yml`'s `nix` channel from stalling on stale `push` runs.
3. **Validation**: run `just ci` (`actionlint`, `zizmor`, `just gh check`, `just gh test`).

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - tiers updated for weekly dry-runs/sizes and daily scheduled cache.yml
- [Migrate Nix binary cache to nix.kixel.quest and retire infra/nix](/quest/0.24/retire-infra-nix.md) - also edits cache.yml
- [Trim brittle YAML-mirroring and shell-stub tooling meta-tests](/quest/0.22.0/ci-trim/tooling-meta-tests.md) - deletes workflow snapshot tests touching cache.yml/nightly.yml
