# [S] Restore Nightly Instructions metrics.json upload past 1 MiB

## Goal

Nightly `Instructions` uploads every deterministic benchmark's instruction counts without hitting the `metrics.json` size cap, restoring continuous regression tracking and release-check coverage.

Non-goals: pruning `rs/moq-net/benches/track.rs` locally, capping deterministic benchmark coverage, or splitting `metrics.json` across multiple artifacts.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12364](https://github.com/moq-dev/moq/issues/12364)): ✅ fix upstream in `kixel-ai/swole` (and `kixel-ai/quest` if needed) and bump pins in `moq` so Nightly `Instructions` uploads every benchmark without capping coverage (rejected: pruning `rs/moq-net/benches/track.rs` locally, multi-artifact splitting).

Placed in `0` because `Instructions` is a release-check member and has failed every scheduled run since [moq-dev/moq#11733](https://github.com/moq-dev/moq/pull/11733) added 297 `moq-net track` benchmarks (~1,770 total), reaching `1,067,845` bytes (`swole: metrics.json is 1067845 bytes, over the 1048576 Kixel Quest reads`).

Upstream root cause verified against `kixel-ai/swole` and `kixel-ai/quest` `main`:
- `kixel-ai/quest` (`packages/web/src/metrics.ts:19,27`) already allows `FILES = 8 << 20` (8 MiB inflated `metrics.json` + `junit.xml`) inside `ARCHIVES = 1 << 20` (1 MiB compressed zip archive). No change is needed in `kixel-ai/quest`.
- `kixel-ai/swole` (`crates/cargo-swole/src/metrics.rs:12,269-274`) still enforces `const LIMIT: usize = 1 << 20` against uncompressed `metrics.json` bytes instead of Kixel Quest's 8 MiB inflated limit. Filed upstream as [kixel-ai/swole#393](https://github.com/kixel-ai/swole/issues/393).

Approach once [kixel-ai/swole#393](https://github.com/kixel-ai/swole/issues/393) lands upstream:
- Bump both the `swole` flake input (`flake.lock`) and the `swole` git rev in root `Cargo.toml` / `Cargo.lock` to the same upstream commit (per `flake.nix:44-47`), regenerating `rs/Cargo.nix`.
- Verify `just rs instructions run` produces `metrics.json` cleanly past 1 MiB (and confirm the compressed zip fits well under Kixel Quest's 1 MiB `ARCHIVES` budget) and confirm Nightly `Instructions` uploads `kixel-metrics` cleanly.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: align `cargo-swole`'s uncompressed `metrics.json` limit with Kixel Quest's 8 MiB inflated `FILES` budget ([kixel-ai/swole#393](https://github.com/kixel-ai/swole/issues/393))

## Closes

- [#12364](https://github.com/moq-dev/moq/issues/12364)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Instructions` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage that reported this failure
