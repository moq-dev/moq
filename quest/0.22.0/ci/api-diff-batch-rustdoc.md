# [S] Batch independent crates in api-diff cargo doc runs

## Goal

In `sh/api-diff/run.sh`, document workspace crates that cannot affect each other's private or public features in shared `cargo doc` invocations instead of serially one crate at a time, proving identical rustdoc JSON output before and after.

## Plan

Imported 2026-12-22 from [#13082](https://github.com/moq-dev/moq/issues/13082). In the five successful code batches of 2026-12-22, the `API diff` step took 24% to 52% of `queue-build.yml` (514 s in run 51031891151, with 420 s across 25 `cargo doc` runs and `moq-net` re-checked 15 times; 1,198 s in run 51005503355 on cold baselines).

Decided 2026-12-22 (afk, /quest-afk): ✅ partition `sh/api-diff/run.sh`'s `cargo doc` invocations by feature-unification independence (both private `_`-prefixed feature edges and transitive public-feature effects) with mandatory rustdoc JSON equivalence verification against isolated serial runs (rejected: keeping every `_`-feature crate isolated serially; blindly merging all crates into one `cargo doc`, which leaks private features across crates).

Current bottleneck and real feature edges:
- `sh/api-diff/run.sh:247-249` puts every crate defining any `_`-prefixed feature on either side into `isolated`, and `sh/api-diff/run.sh:318-332` runs a separate `cargo doc` per isolated crate (plus a separate baseline `cargo doc` on cache miss).
- Real private-feature edges exist between published workspace crates and must never be unified into the target crate's batch: `moq-relay` -> `moq-tokio/_relay` (`rs/moq-relay/Cargo.toml:63`) -> `moq-net/_relay` (`rs/moq-tokio/Cargo.toml:35`), `moq-relay[jemalloc]` -> `moq-uring/_probe` (`rs/moq-relay/Cargo.toml:37`), `moq-archive` -> `moq-net/_archive` (`rs/moq-archive/Cargo.toml:23`), `moq-net` -> `kixel-net/_wire` (`rs/moq-net/Cargo.toml:56`), `moq-stats[bench]` -> `moq-net/_fuzz` (`rs/moq-stats/Cargo.toml:25`), and `moq-tokio` / `moq-uring` -> `kuic/_quiesce` (`rs/moq-tokio/Cargo.toml:61`, `rs/moq-uring/Cargo.toml:42`).
- Define a batch conflict precisely: two selected crates conflict when one crate's resolved dependency graph enables a feature on the other that the target's own invocation leaves off (a `_`-prefixed private feature on either side, or on the baseline side a released feature `X` dropped by `sh/api-diff/run.sh:234-236` because current renamed it to `_X`). Do not split crates merely because they enable different public features on a shared third-party or workspace dependency; `sh/api-diff/run.sh:313` already unifies public features across its shared build, and the mandatory rustdoc JSON equivalence check below catches any unexpected public-feature side effect across shared dependencies.

Steps:
- Add a small graph-partitioning helper under `sh/api-diff/` (reading `cargo metadata` for the current workspace and, on baseline cache misses, the baseline manifest's resolved graph) that groups selected crates into conflict-free `cargo doc` batches using explicit `crate/feature` lists (no `--all-features` when a batch contains any `_`-feature crate) so no batch activates an excluded feature (`_`-prefixed or dropped baseline `X`) on another member of that batch. Apply the same batching to cold baseline runs (one synthetic manifest per baseline batch, keeping `Cargo.lock` pinning from [#12986](https://github.com/moq-dev/moq/pull/12986) and per-crate baseline cache keys).
- Verify exact rustdoc JSON equivalence across every published library crate in the workspace: capture the rustdoc JSON produced by the current isolated per-crate invocations and compare it against the batched invocations (both current and cold baseline), confirming zero diff in rustdoc JSON (and identical `cargo semver-checks` and `reexports.py` outcomes). If any crate differs due to transitive public-feature unification on a shared dependency, record that edge in the partitioner and re-verify zero diff.
- Extend `sh/api-diff/run.test.py` (registered in `sh/gh/test.txt` and `quest.toml`) with offline tests covering: crates that safely share a batch (including differing public features on a shared dependency when JSON matches), a dependent that enables a dependency's `_`-prefixed feature (forcing separate batches so the private item stays absent from the dependency's docs), and a baseline crate whose released feature `X` was renamed to `_X` on current.
- Measure before and after wall time and `cargo doc` invocation count on a full Rust `api-diff` run and record the numbers in the PR's `## Validation`.
- Coordinate with open PR [#12841](https://github.com/moq-dev/moq/pull/12841), which also edits `sh/api-diff/run.sh` (adds the `floors` backend without changing `rust()`'s doc loop).

Public API: none. Wire: none.

## Closes

- [#13082](https://github.com/moq-dev/moq/issues/13082)
