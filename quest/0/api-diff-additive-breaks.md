# [S] Fix the @moq/net api-diff break

## Goal

`just api-diff --deny` (Nightly's `api-diff / Public API` job and `release`'s API gate) passes on `main` while `version.json` has `phase == "additive"`, with `@moq/net`'s additive-phase break restored compatibly.

## Plan

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, `api-diff / Public API`). The Rust surfaces it failed are settled: `moq-net`'s and `moq-tokio`'s item-level `*_missing` failures are re-exports from `kixel-net` and `moq-crypto`, which `sh/api-diff/reexports.py` verifies against their released shapes and reads as `re-exported`. `moq-net`'s `ClaimShape` variants and `fuzz::evict` sit behind the private `_fuzz` feature, which api-diff leaves out on both sides.

- `Connection.Session` (`js/net/api/index.api.md:236`) added a required `consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer;` method absent from the released `0.22.1` interface, so existing implementations stop satisfying `Connection.Session` (`sh/api-diff/breaks.awk` correctly flags this as breaking). Make the addition additive, for example as an optional method, a standalone helper, or a class-only method, without adding a required member to the released interface.
- Confirm `just api-diff --deny js` passes. If the break is intentional and needs a maintainer decision on reverting vs deferring to `0.23`, surface it under PR `## Waiting`.

Public API: restores additive `0.22.x` compatibility on `@moq/net`. Wire: none.
