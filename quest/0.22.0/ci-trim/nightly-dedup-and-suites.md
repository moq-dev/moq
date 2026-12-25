# [M] Deduplicate Nightly workflows and move heavy daily suites to Weekly

## Goal

Eliminate duplicate builds and self-interop across `.github/workflows/nightly.yml`, `nightly-signal.yml`, `features.yml`, `suite-tests.yml`, `quic-interop.yml`, `c.yml`, and `cpp.yml`, moving heavy signal-only daily suites to `.github/workflows/weekly.yml` and heavy weekly release-check members to the dedicated `.github/workflows/weekly-release.yml` caller (keeping fast smoke coverage daily and strictly-green pre-cut release verification intact in `RELEASE.md` until `release-checks.yml` lands).

Non-goals: dropping any formal verifier, sanitizer, platform, or feature combination; changing `queue-build.yml` PR checks; duplicating [moq-dev/moq#13761](https://github.com/moq-dev/moq/pull/13761)'s QIR role split (preserve its role parallelism on the weekly runs).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ delete all pure CI duplicates and move heavy unconditional daily suites to Weekly (~4,300 job-min/wk cut here; rejected: deleting pure duplicates only; keeping TSan/sweeps/Gate daily).

Changes:

1. **`quic-interop.yml` & `nightly-signal.yml`** (-1,698 m/wk from 277.2 m/day):
   - Delete `kuic` (self-interop, 34.8 m/day = 244 m/wk, duplicated by `kuic` unit/`quic-sim`/`quic-stress`/`moq-tokio` tests) from `matrix.peer` in `.github/workflows/quic-interop.yml` (and the self-pair default in `test/quic-interop/run.sh` if no longer needed for CI; keep `--peers kuic` manual support if trivial).
   - Move `quic-interop` (4 external peers: `quic-go`, `ngtcp2`, `quiche`, `quinn`), `kani` (`suite-kani.yml`, 53.0 m/day), and `oss-scanner` (13.7 m/day) from daily `nightly-signal.yml` to `weekly.yml` (keeping `workflow_dispatch` on `quic-interop.yml` for `kuic` PRs).
2. **`features.yml` & `rs/justfile`** (-420 m/wk from 92.1 m/day):
   - Fold `RUSTC_WORKSPACE_WRAPPER=clippy-driver` + `CARGO_BUILD_WARNINGS=deny` into `rs features test` (matching `just rs test`), dropping the separate full-workspace `--all-features` clippy compile from `rs features lint` (keep `cargo doc --workspace --all-features --no-deps`).
   - Run full-workspace `--all-features` nextest weekly in `.github/workflows/weekly-release.yml`; in daily Nightly `features.yml`, test only crates that declare non-default feature-gated test targets (`isolated`, `media`, `crates`, plus `doc`).
3. **Standalone `c.yml` & `cpp.yml` deletion** (-76 m/wk):
   - Delete `.github/workflows/c.yml` and `.github/workflows/cpp.yml` (and remove their calls from `nightly.yml` and references in `alert.yml`/`sh/gh/`). Run `c sanitize` and `cpp sanitize` with `CC=clang CXX=clang++` so clang coverage rides on the sanitizer build instead of compiling `c/moq` and `cpp/moq` 6x/night.
4. **Move unscoped `Gate` & `api-diff` to `weekly-release.yml`** (-453 m/wk):
   - Move `.github/workflows/nightly.yml`'s `gate` (43.6 m/day) + `gate-issue` and `api-diff` (32.1 m/day, already run scoped on every `main` merge by `queue-build.yml` / [ci-local-api-diff](/quest/0.22.0/ci-local-api-diff.md)) into `.github/workflows/weekly-release.yml` (creating it if [weekly-dry-runs-and-cache](/quest/0.22.0/ci-trim/weekly-dry-runs-and-cache.md) has not yet landed, and registering `Weekly release` in `alert.yml` + `sh/gh/alert.test.ts`).
5. **Consolidate `suite-tests.yml`** (-1,250 m/wk from 287.5 m/day):
   - Split weekly `suite-tests` callers cleanly by tier: route the weekly release-check lanes (`rs tsan {core,relay,media}` 54.0m, `rs sweep` 22.6m, and full-seed `rs quic-sim` 19.4m / `test route-sweep` 18.0m / `test route-race` 17.3m) to `.github/workflows/weekly-release.yml`, and route the weekly signal-only lanes (`test fault-schedules` 39.5m, `test soak` 15.8m, `test route-bench`, `test steady`, `miri`, `miri-seeds`) to `.github/workflows/weekly.yml`, while keeping a fast ~1/10th-seed daily smoke for `quic-sim`, `route-sweep`, and `route-race` in daily `nightly.yml`.
   - Pack the remaining small 1-6 min daily lanes (`rs doctest`, `rs multicast`, `rs quic-stress`, `rs render-sw`, `rs rung-disable`, `rs watch-shaped`, `rs cli-export`, `rs audio-devices`, `rs v4l2`, `test drain`, `test qmux`, `test drill impaired`, `test json-properties`, `test resume-model`, `test hang-fuzz`, `test hls-player`, `js worklet-matrix`) into 2-3 grouped runners (e.g., `.#rs` batch, `.#default` batch, plus `rs uring`/`rs v4l2` kernel-privileged runner) to eliminate ~35 m/day of repeated Nix/checkout/mbx setup.
6. **Pre-cut release instructions (in the same PR)**:
   - In the same PR that moves any release-check member out of `nightly.yml`, update `RELEASE.md:22` and `quest/0.22.0/release/cut.md` (if not already updated by [weekly-dry-runs-and-cache](/quest/0.22.0/ci-trim/weekly-dry-runs-and-cache.md)) to require a passing `Weekly release` run dispatched at the candidate SHA alongside `Nightly`, `TS`, and `Video` until [release-checks](/quest/0.24/release-checks.md) lands, while signal-only `Weekly` runs never gate a cut.
7. **Validation**: run `just ci` (`actionlint`, `zizmor`, `just gh check`, `just gh test`).

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - reflects these daily/weekly tiers
- [Run scoped API diff in just ci](/quest/0.22.0/ci-local-api-diff.md) - covers per-PR additive API diff
- [Trim brittle YAML-mirroring and shell-stub tooling meta-tests](/quest/0.22.0/ci-trim/tooling-meta-tests.md) - removes brittle workflow-structure assertions
