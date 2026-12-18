# [S] Local dev-loop and build speed

## Goal

Cut local edit-compile-test and `just check` turnaround across Rust, FFI, JS/TS, and Nix by 5x to 25x (targeting ~3 to 5 s for warm incremental Rust and JS edits, and ~1 to 3 s for diff-scoped local lints), while moving generic cross-repo runner, linker, caching, and polyglot lint capabilities into `kixel-ai/swole` (Rust) and `kixel-ai/quest` (polyglot checks) so `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` all share one fast tool.

Non-goals: changing GitHub merge-queue policy, runner concurrency, or `rs_cross` CI scope (explicitly left unchanged); building custom `moq`-only test runners or test caches that duplicate `kixel-ai/swole`; repeating previously rejected experiments (Cranelift, `--jobs-frontend=8`, thin LTO for release, `BTreeMap` key sharing).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- Scope: ✅ target both `moq-relay`'s media data plane and developer feedback loops (rejected: relay only, dev loops only, client/browser latency, `quest` CLI, drop).
- Rust compile/link overhaul: ✅ full Rust overhaul (split-moq-net-tests + [moq-wire split](/quest/0.23/moq-wire-crate.md) + fast linker `mold`/`lld` + single `cdylib` FFI dev build + integration test binary consolidation), with anything generic planned and implemented in `kixel-ai/swole` (rejected: keeping `moq-net` one crate; skipping Rust build changes).
  Superseded 2026-12-07 (maintainer, [moq-dev/moq#10989](https://github.com/moq-dev/moq/pull/10989)): split-moq-net-tests shipped only its in-crate half, [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872), which moved every inline `moq-net` test module into its own file. Its remaining move of black-box suites into external test targets was dropped and the quest deleted: only 178 of 34,361 candidate test lines compile against `moq-net`'s public API, and even moving all of them cuts `moq_net "lib" (test)` by 13.4% of rustc instructions with no measurable incremental wall-time gain. The remaining test-edit win was gate selection, [moq-dev/moq#10890](https://github.com/moq-dev/moq/issues/10890); its quest (`rs-select-cfg-test-src.md`) was deleted and the issue closed 2026-12-07 (maintainer, backlog audit in [moq-dev/moq#11091](https://github.com/moq-dev/moq/pull/11091)) as not worth its cost, so `sh/rs/select.sh` keeps treating every `src/` edit as a library change.
  Superseded 2026-12-11 (maintainer, [moq-dev/moq#11298](https://github.com/moq-dev/moq/pull/11298)) for the single `cdylib` FFI dev build: both dev FFI builds stay (maturin forces `cdylib` for py, and go/c/cpp/obs/swift prove the static link); merging them saves only ~4 CPU-s per warm run and ~20 CPU-s plus 2.2 GiB per fresh worktree. Integration-test consolidation shipped only for `moq-auth` ([moq-dev/moq#11279](https://github.com/moq-dev/moq/pull/11279)).
- Workflow, queue, and JS/TS scope: ✅ local `just check`/Nix and incremental JS/TS only, leaving merge queue policy unchanged (rejected: changing merge queue batching/CI policy; merge queue only).
- Cross-repo shared tooling home: ✅ grow `kixel-ai/swole` into the shared fast runner across `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` (fast-linker `mold`/`lld` support alongside `RUSTFLAGS`, `swole test`, diff-scoped polyglot repo lints over `mbx-cache`, and incremental Bun/TS checks), keeping `kixel-ai/quest` focused on quests and CPU admission, and keeping `moq`-specific wins here (rejected: splitting between `swole` and `quest`; creating a brand-new shared CLI repo; keeping `swole` Rust-only and optimizing only inside `moq`).
  Superseded 2026-11-28 in `kixel-ai/swole` (maintainer, `/quest-plan`, swole's `quest/m0/fast-linker.md`): the polyglot check/lint/JS runner over `mbx-cache` moved to `kixel-ai/quest`, which owns `quest run` ([its CI epic](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/README.md)), and caches by content rather than by diff; `swole` keeps the fast linker and `swole test`.

Children in this epic cover the `moq`-specific wins and the adoption of `kixel-ai/swole`:

1. JS/TS: parallel local checks and cached API reports and doc site builds shipped in [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280); [moq-dev/moq#12192](https://github.com/moq-dev/moq/pull/12192) brought a warm `@moq/net` edit's check from a 5.6 s to a 4.1 s median by reusing dependents' API reports across internal edits; repeat builds in all-package runs moved to [moq-dev/moq#12227](https://github.com/moq-dev/moq/issues/12227)
2. Fast linker: settled in [moq-dev/moq#11624](https://github.com/moq-dev/moq/pull/11624) on `rust-lld`, rustc's default on `x86_64-unknown-linux-gnu` since 1.90; `mold` saved only 0.2 to 0.65 s per link against a 24 to 33 s warm `moq-net` edit-to-link loop and would split every `mbx` key, so nothing is configured. `swole test` and `quest.toml` polyglot caching were promoted to [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md) and quest-task-cache (landed)

Once all children merge, record a before/after table of warm incremental Rust (`moq-net`, `moq-wire`, `moq-ffi`), JS (`@moq/net`), and non-code `just check` wall and CPU times in the closing PR.

## Closes

- [#10647](https://github.com/moq-dev/moq/issues/10647)

## Related

- [Audit build and CI cost](/quest/0.24/audit-cost.md) - recurring build and test cost audit
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - breaks the 41-crate rebuild cascade on wire/route edits
