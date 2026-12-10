# [M] Roll out swole test for content-addressed Rust ELF test caching

## Goal

Replace `cargo nextest`, `sh/rs/nextest.sh`, and `.config/nextest.toml` in `moq` with `swole test` (and `swole check` for build-only compile/lint steps), enabling content-addressed Rust ELF test caching over `mbx-cache` across local runs and `.github/workflows/queue-build.yml` and retiring the Rust `memo` whole-tree snapshots in `sh/dispatch.sh` (`rs`, `rs_cross`, `carla_bridge`), as the near-term Rust test-caching bridge until `kixel-ai/rust2`'s `vango test` reaches `moq` parity.

Non-goals: duplicating `swole test`'s runner/sandbox/caching logic inside `moq`; changing merge-queue gate semantics; duplicating self-hosted `mbx` remote caching or unpinning `mbx` 2.0.0.

## Plan

Promoted out of legacy [adopt-swole-runner](/quest/m4/dev-loops/adopt-swole-runner.md) into `0.22.x` so `moq` adopts `swole test` immediately once its remaining upstream prerequisites land in `kixel-ai/swole`:

- [elf-digest](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/elf-digest.md) (loaded-ELF segment digests excluding non-loaded debuginfo/host paths so `mbx-cache` keys share cleanly across worktrees and hosts),
- [build-profile](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/build-profile.md) (default `line-tables-only` debuginfo and debugless `build-override` aligned with Cargo profile flags),
- [check](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/check.md) (`swole check` reusing `swole test`'s exact `--emit=metadata,link` build and pre-build cache),
- cross-host `mbx-cache` test-result sharing ([`quest/m1/test/README.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/README.md)).

Implementation steps once unblocked:

- Bump the `swole` flake input in `flake.lock`.
- Replace `cargo nextest`, `sh/rs/nextest.sh`, and `.config/nextest.toml` in `rs/justfile`, `sh/rs/select.sh`, and `sh/dispatch.sh` with `swole test` (and `swole check` where only compile+lint is needed, keeping `cargo test --doc` for doctests) and retire the Rust `memo` snapshots in `sh/dispatch.sh` once per-target `swole test` caching replaces them.
- Preserve special concurrency/isolation constraints (`io-uring` `--jobs 4`, exclusive `benchmark_socket_queues`/`v4l2` `--jobs 1` invocations), preserve or port Nightly benchmark JUnit reporting (`sh/gh/nightly.sh:96` reading `target/nextest/bench/junit.xml` from `.config/nextest.toml:85-87`), and remove hardcoded `NEXTEST_TEST_THREADS=4` in `sh/local.sh`.
- Verify `CI_STRICT` test gating still holds cleanly (tests guarded by `CI_STRICT` must never reuse a non-strict local cached pass).
- Measure before and after wall and CPU times on a warm crate edit and a cached rerun, and record the numbers in the PR body.

This serves as the production Rust test-caching bridge while `kixel-ai/rust2`'s `vango test` (which absorbs `swole test` per [kixel-ai/swole#294](https://github.com/kixel-ai/swole/issues/294)) matures; once `vango test` achieves `moq` parity (see [dogfood-vango-sync-tests](/quest/parked/dogfood-vango-sync-tests.md)), `moq` migrates from `swole test` to `vango test`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: land [`quest/m1/test/elf-digest.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/elf-digest.md), [`quest/m1/test/build-profile.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/build-profile.md), and [`quest/m1/test/check.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/check.md) alongside cross-host `mbx-cache` test-result caching ([`quest/m1/test/README.md`](https://github.com/kixel-ai/swole/blob/main/quest/m1/test/README.md)); verify those quests are deleted from `kixel-ai/swole`'s `main` and bump the `swole` input in `flake.lock`

## Related

- [Cut just check Rust CPU: lint-targets, lane oversubscription, memo_key, and CI_STRICT](/quest/0.22.x/cut-just-check-rust-cpu.md) - immediate `moq`-side Rust CPU cuts before `swole test` lands ([#11163](https://github.com/moq-dev/moq/issues/11163))
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.x/quest-task-cache.md) - companion polyglot task-caching rollout in `0.22.x`
- [Adopt swole fast linker in moq](/quest/m4/dev-loops/adopt-swole-runner.md) - remaining fast-linker portion of the original dev-loops quest
- [Dogfood vango on kixel-net and moq-net pure sync tests](/quest/parked/dogfood-vango-sync-tests.md) - long-term `vango test` successor
- [moq-dev/moq#11255](https://github.com/moq-dev/moq/pull/11255) - open PR inheriting runner remote `mbx` cache on self-hosted Linux
- [moq-dev/moq#11203](https://github.com/moq-dev/moq/pull/11203) - open PR unpinning `mbx` 2.0.0 on `main`
- [moq-dev/moq#11204](https://github.com/moq-dev/moq/pull/11204) - open PR unpinning `mbx` 2.0.0 on `release`
