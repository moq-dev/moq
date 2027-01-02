# [M] Cut high-waste async CI compute in Nightly, Action smoke, and Cache

## Goal

Eliminate ~35+ hours/week of low-signal hosted GitHub Actions compute identified in the 2027-01-02 audit:
1. **Retire `Nightly / Fuzz smoke (0..3)`** (saves **2.2 GHA hrs/day = ~15.4 hrs/week**): Weekly already fuzzes every target for 5–15 min; daily 60s fuzzing spends ~95% of its compute cold-compiling ASan fuzz binaries.
2. **Shrink `Action smoke / snek`** (saves **~90 runner-min per `.github/actions/**` edit**, 5.1 hrs in 3d): replace the full 353-step cold `just rattle` proof on 3 OSes (20–37m each) with a fast 1-crate smoke check (<2 min/OS).
3. **Stop redundant daily cold `Nightly / Tests (rattle-arm64/x64)`** (saves **42 GHA min/day**): skip cold cross-arch full re-proves when `rattle/` / `snek.toml` / `flake.lock` did not change (or move full cold cross-arch re-prove to `weekly-release.yml`), while keeping `rattle-rust --release` coverage on `rattle/` changes.
4. **Fix `Cache` (`cache.yml`, saves ~1.5 GHA hrs/day = ~10.5 hrs/week)**: eliminate the double release compilation in `sh/gh/cache-runtime.sh` (`warm_mbx_package` + `nix build`) and stop rebuilding daily when runtime closure inputs have not changed (refreshing only on input change or weekly to stay well inside the 14-day B2 lifecycle expiry).

Non-goals: touching `queue.yml`/`queue-build.yml` `main` merge tiering (tracked in [ci-10m-main-queue-tiering.md](/quest/0.22.0/ci-10m-main-queue-tiering.md)); removing Weekly fuzzing (`suite-weekly.yml`); moving `Interop` or `Weekly release / Gate` to `public-async` (tracked in [ci-interop-public-async.md](/quest/0.23.x/ci-interop-public-async.md) and [ci-weekly-release-gate-public-async.md](/quest/0.23.x/ci-weekly-release-gate-public-async.md)).

## Plan

Decided 2027-01-02 (maintainer, `/quest-plan` for `kixel-ai/quest#3220` worth-it compute rule): ✅ cut all three high-waste async sinks (retire daily Fuzz smoke, shrink `Action smoke / snek` to a 1-crate smoke + skip unchanged daily cold `rattle-arm64/x64` re-proves, and fix `Cache` double-build + input-scoped/weekly cadence) (rejected: keeping daily Fuzz smoke; keeping daily cold `rattle-arm64/x64`).

### Measured baseline (ClickHouse `v_workflow_jobs`, 3d window ending 2027-01-02)

- `Nightly / Fuzz smoke (0..3)`: 4 shards × 29–38 min daily = **6.6 GHA hrs in 3 days** (2.2 hrs/day).
- `Action smoke / snek`: 5 runs in 3 days across `ubuntu-22.04` (21–30m), `ubuntu-22.04-arm` (18–21m), `macos-latest` (20–37m) = **5.1 GHA hrs in 3 days**.
- `Cache / Runtime build`: `ubuntu-24.04` (45–54m) + `ubuntu-24.04-arm` (38–47m) every day = **4.5 GHA hrs in 3 days** (144.4 hrs over 14d prior to moving off `push: [main]`). `sh/gh/cache-runtime.sh:27-90` compiles `moq-relay`, `moq-cli`, `moq-shaper` once via `warm_mbx_package`, then runs `nix build .#moq-relay .#moq .#moq-shaper` again inside Nix.
- `Nightly / Tests (rattle-arm64)` + `Tests (rattle-x64)`: **21–22 min each** every night running cold `just rattle` even when `rattle/` has not changed.

### Implementation steps

1. **Retire `Nightly / Fuzz smoke` (`.github/workflows/nightly.yml`)**:
   - Remove the `fuzz-smoke` job from `.github/workflows/nightly.yml` (Weekly's `suite-weekly.yml` fuzzing remains the fuzzing owner).
   - Update any workflow/test inventory or alert assertions (`sh/gh/test-inventory.py`, `sh/gh/alert.test.ts`, `sh/gh/workflow-security.test.ts`, `CONTRIBUTING.md`, `quest/0.24/nightly-batch.md`).
2. **Shrink `Action smoke / snek` (`.github/workflows/action-smoke.yml`)**:
   - Replace `just rattle` (which proves all 353 steps cold on 3 OSes) with a focused action smoke test that verifies `.github/actions/snek` installed a working `snek` binary, runs `snek --version`, `snek fetch`, `snek toolchain` (where supported), and proves one small leaf crate (e.g. `rattle/paths` or `rattle/waiters`) instead of the whole workspace, tightening `timeout-minutes` to `10`.
3. **Eliminate redundant daily cold `rattle-arm64` / `rattle-x64` (`.github/workflows/suite-tests.yml`, `.github/workflows/weekly-release.yml`)**:
   - Move full cold cross-arch `rattle` re-proving (`rattle-arm64` and `rattle-x64`) out of unconditional daily `suite-tests.yml` (`tier: nightly`) into `tier: weekly-release` (so every release candidate and weekly release check still verifies full cold arm64 + x64 proofs, while every `rattle/` PR continues to run `just rattle` on `main` queue), or gate the daily job on `rattle/` / `snek.toml` / `flake.lock` changes since the previous green run.
   - Coordinate with [ci-10m-main-queue-tiering.md](/quest/0.22.0/ci-10m-main-queue-tiering.md) so `rattle-rust --release` + `live_cases` bench runs asynchronously without repeating 20-minute cold proof builds on unchanged days.
4. **Fix `Cache` double-build and cadence (`sh/gh/cache-runtime.sh`, `.github/workflows/cache.yml`, `sh/gh/cache.test.ts`)**:
   - Profile why `Cache / Runtime build` takes 48.6 min (x64) / 38.2 min (arm64): inspect `mbx` hit/miss logs in both `warm_mbx_package` and `nix build` inside `sh/gh/cache-runtime.sh`. Fix the root cause of the double compile (e.g., eliminate redundant compilation or fix cache-key mismatch between the warm pass and the Nix sandbox pass so the Nix pass gets ~100% hits, or build once cleanly).
   - Skip rebuilding & publishing `cache.yml` on days where the runtime packages' closure inputs (`Cargo.lock`, `rs/`, `flake.lock`, `nix/`) haven't changed since the last successful `cache-rev` AND that `cache-rev` is <7 days old (refreshing at least weekly to stay inside B2's 14-day object expiry, and always running on `workflow_dispatch`). Update `sh/gh/cache.test.ts` and `just gh check`.
5. **Verify**:
   - Run `just gh check`, `just gh test`, and `just ci`.
   - Dispatch `Action smoke` and `Cache` after landing (or verify in dry-run/local test) and confirm `Action smoke / snek` drops from 20–37m to <3m and `Cache / Runtime build` cuts build time significantly without breaking `Smoke / nix`.

Public API: none. Wire: none.

## Related

- [Cap main merges at 10 minutes by moving heavy strict checks async](/quest/0.22.0/ci-10m-main-queue-tiering.md) - coordinates `rattle-rust --release` async placement
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - future diff-scoped batch runner
- [Every release candidate runs moq's release checks on Quest's stable queue](/quest/0.24/release-checks.md) - release-gating tier definitions
- [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) - 10-minute merge ceiling and worth-it compute vision update
