# [M] Adopt swole's fast linker and test runner, and quest's cached polyglot checks

## Goal

Adopt the generic fast dev-loop capabilities from `kixel-ai/swole` and `kixel-ai/quest` in `moq`: enable fast linking now that `swole` merges Cargo-configured `rustflags` instead of refusing them, replace `cargo nextest` + `.config/nextest.toml` with `swole test` (sharded parallel runner with cross-host `mbx-cache` test caching and `--no-clippy` local opt-out), and retire `sh/dispatch.sh`'s 905-line hand-rolled diff-routing, full-repo `markdown`/`shell`/`biome`/`justfile` scans, and whole-tree `memo` snapshots while preserving stacked-PR base resolution.

Non-goals: duplicating generic Rust runner, linker, or polyglot check machinery inside `moq`; changing merge-queue policy (the queue keeps its existing gate semantics while benefiting from faster local and test execution).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- ✅ Grow `kixel-ai/swole` into the shared fast runner across `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` (fast-linker `mold`/`lld` support alongside `RUSTFLAGS`, `swole test`, diff-scoped polyglot repo lints over `mbx-cache`, and incremental Bun/TS checks), then adopt it here rather than maintaining custom orchestration in `moq` (rejected: splitting between `swole` and `quest`; creating a new shared repo; keeping `swole` Rust-only and fixing `sh/dispatch.sh` only inside `moq`).

Superseded 2026-11-28 in `kixel-ai/swole` (maintainer, `/quest-plan`, recorded in swole's `quest/m0/fast-linker.md`), the newest decision: ✅ the shared polyglot check/lint/JS runner over `mbx-cache` moved from `swole` to `kixel-ai/quest`, which already owns `quest run` and `quest fmt`; its content-addressed task dispatcher is [kixel-ai/quest's CI epic](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/README.md) (rejected: adding a polyglot runner to `swole`). `swole` also dropped Git-diff benchmark selection ([kixel-ai/swole#58](https://github.com/kixel-ai/swole/pull/58) closed, [kixel-ai/swole#63](https://github.com/kixel-ai/swole/pull/63)) for content-addressed result reuse ([kixel-ai/swole#65](https://github.com/kixel-ai/swole/pull/65)), so nothing in `swole` is diff-scoped. `swole` keeps the fast linker ([kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61)) and `swole test` ([kixel-ai/swole#56](https://github.com/kixel-ai/swole/pull/56)).

What this quest wires into `moq` once `kixel-ai/swole` and `kixel-ai/quest` ship those capabilities (land in clean incremental PRs as each ships):

1. **Fast linker (`mold` / `lld`)**: After [kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61), `swole` merges `.cargo/config.toml` `rustflags` and auto-selects bundled `rust-lld` only where `rustc` does not already default to it and no linker is configured, so first measure whether `rust-lld` (already the default on `x86_64-unknown-linux-gnu` since `rustc` 1.90) is enough before adding `mold` to `flake.nix` and configuring it, keeping `mbx` cache keys identical between local dev and CI. Verify UniFFI ELF metadata symbols remain intact for `moq-ffi` and release/Nix builds stay on the standard linker. Target: 3x to 8x faster link step (warm incremental `moq-net` / `moq-wire` edit drops from ~14 s to ~4 to 5 s).
2. **`swole test` adoption**: Bump the `swole` flake input, replace `cargo nextest` + `sh/rs/nextest.sh` + `.config/nextest.toml` with `swole test` (preserving `io-uring` `--jobs 4` and exclusive `benchmark_socket_queues`/`v4l2` `--jobs 1` invocations per `swole`'s `quest/m1/test/README.md`), and remove hardcoded `NEXTEST_TEST_THREADS=4` in `sh/local.sh`.
3. **Polyglot checks and caching through `quest run`**: Replace whole-tree `git write-tree` `memo` snapshots in `sh/dispatch.sh` with `quest.toml` tasks that `quest run` (owned by [kixel-ai/quest's CI epic](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/README.md)) skips by content-addressed digest, per task and per crate, and move repo-wide local lints (`markdown` copying every `.md` file to `/tmp`, `shell`, `biome`, `taplo`, `nixfmt`, `justfile`) into those tasks (keeping full-tree sweeps in `just ci --all` and Nightly). Retire `sh/changed.sh` only if content-addressed skipping makes its diff unnecessary; while any task still selects by diff, preserve stacked-PR base resolution: when a stacked branch tracks its own pushed head (and may restore a file to `main` relative to its stack parent), local upstream resolution alone sees an empty or wrong diff, so keep the explicitly resolved PR base and open-PR base metadata lookup (or a cached/configured stack base).

Measure before and after warm edit-to-pass wall and CPU times across (a) non-code `.md`/script edits (target ~15 to 60 s -> ~1 to 3 s), (b) warm Rust crate edits, and (c) cached re-runs.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: merge fast-linker `rustflags` merging ([kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61)), which unblocks item 1 alone; check the PR and the `swole` input in `flake.lock`
- kixel-ai/swole: merge `swole test` ([kixel-ai/swole#56](https://github.com/kixel-ai/swole/pull/56)) and its cross-host test-result cache ([swole's `quest/m1/test/mbx-cache.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/mbx-cache.md)), which item 2 needs before nextest leaves, since without the cache another host reruns every passing batch; check that quest is gone from swole's tree and the `swole` input in `flake.lock`
- kixel-ai/quest: ship cross-host task-result sharing ([kixel-ai/quest's `quest/m0/ci/task-cache-remote.md`](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/task-cache-remote.md), in [its CI epic](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/README.md)) for item 3's checks to reuse passes across hosts; local per-host task caching and per-crate digests already ship in the pinned `quest`, so item 3 can start on them; check that quest and the `quest` input in `flake.lock`

## Related

- [Single cdylib FFI dev build and consolidated Rust integration test binaries](/quest/m4/dev-loops/ffi-and-test-linking.md) - reduces link count before `mold`/`lld` speeds up each link
- [Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks](/quest/m4/dev-loops/js-incremental.md) - immediate `moq`-side JS speedup that feeds into `kixel-ai/quest`'s shared cached checks
