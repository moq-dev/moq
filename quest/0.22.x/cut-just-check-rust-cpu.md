# [M] Cut just check Rust CPU: lint-targets, lane oversubscription, memo_key, and CI_STRICT

## Goal

Cut local `just check` and `just ci` Rust CPU and wall time by serializing and bounding concurrent Rust Cargo lanes, eliminating `lint-targets`'s double-compilation of workspace libraries, excluding non-affecting env vars like `NEXTEST_PROFILE` from `test:rs`'s `memo_key`, and gating heavy isolated lints (`rs_cross`, `send-depth`, `no-async`, `net-fuzz`, `media-defaults`, `frame-drop`) on `CI_STRICT` while keeping them enforced in `just ci` and the merge queue.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11163](https://github.com/moq-dev/moq/issues/11163). Placed in `0.22.x-later` as Wave 2 patch-safe local dev-loop and CI cost work (complementing [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) without waiting on external `kixel-ai/swole` PRs).

Decided 2026-12-08 (maintainer, `/quest-import` of [#11163](https://github.com/moq-dev/moq/issues/11163)):
- ✅ Gate `rs_cross`, `send-depth`, and isolated feature lints (`no-async`, `net-fuzz`, `media-defaults`, `frame-drop`) on `CI_STRICT` (matching `cargo doc`, enforced in `just ci` and `queue-build.yml`), alongside Rust lane serialization/bounding, `NEXTEST_PROFILE` `memo_key` exclusion, and eliminating `lint-targets`'s double-compile (rejected: gating only `rs_cross` on `CI_STRICT`; keeping all isolated lints in local `just check`).

Verified state on `main`:
- **`lint-targets` double-compile** (`rs/justfile:428-435`, `sh/rs/select.sh:286-306, 345-384`): `check:rs` runs `cargo check --benches --examples` (`--emit=metadata`) under `clippy-driver` with only `benches-examples` required features, then `test:rs` runs `cargo nextest run --tests` with different features and `--emit=metadata,link`, compiling and linting all downstream workspace libraries twice on hub edits (like `moq-json`).
- **Concurrent Rust lane oversubscription** (`sh/dispatch.sh:134-142, 546`, `sh/rs/cross-lint.sh:41-46`, `sh/rs/select.sh:274-278`, `rs/justfile:57-89`, `sh/local.sh:12`): `CHECK_JOBS=3` runs `rs`, `rs_cross` (`target/cross`), and `carla_bridge` in separate lanes with unbounded `CARGO_BUILD_JOBS`, while `check:rs` forks `send-depth` (`target/send-depth`) and 11+ parallel lint jobs, and `nextest` spawns binaries with unbounded Tokio worker threads.
- **Unconditional heavy isolated compiles in local `just check`** (`rs/justfile:67-71`, `sh/rs/select.sh:274-331, 386-408`): `cargo doc` is already gated on `CI_STRICT`, whereas `rs_cross` (macOS + Windows clippy), `send-depth` (nightly rustc), `no-async`, `net-fuzz`, `media-defaults`, and `frame-drop` run on every local `just check`.
- **`memo_key` invalidation** (`sh/dispatch.sh:610`): hashes all exported env vars including `NEXTEST_PROFILE` and `CI_STRICT`. `[profile.ci]` in `.config/nextest.toml:91-95` only relaxes `slow-timeout` (30s -> 60s) and sets `failure-output = "immediate-final"`, so `NEXTEST_PROFILE` does not weaken test coverage. By contrast, `CI_STRICT` **does** affect Rust test behavior: ~25 Rust test files (`rs/moq-uring`, `rs/moq-relay/src/uring.rs`, `rs/moq-relay/tests/integration/*.rs`, `rs/moq-tokio/src/mdns.rs`, `rs/moq-mux`, `rs/moq-video`) check `std::env::var_os("CI_STRICT").is_none()` to skip locally on unsupported hosts (e.g. missing io_uring/v4l2/multicast) and fail under `CI_STRICT=1`, so `CI_STRICT` must stay in `test:rs`'s `memo_key`.

Implementation guidance:
- Put `rs`, `rs_cross`, and `carla_bridge` on one shared `lane=rust` in `sh/dispatch.sh` (verify against `CHECK_JOBS=1` with `CHECK_TIMES`), bound `TOKIO_WORKER_THREADS` in test runs where helpful, and ensure concurrent Cargo invocations do not oversubscribe host cores.
- Gate `rs_cross`, `send-depth`, and isolated feature lints (`no-async`, `net-fuzz`, `media-defaults`, `frame-drop`) on `CI_STRICT` (matching `cargo doc`) so local `just check` stays lean while `just ci` (`.githooks/pre-push`) and `queue-build.yml` enforce the full set. Note: unlike moving `send-depth` to Nightly (reversed in `quest/m3/ci/README.md:162-166`), `CI_STRICT` still gates every merge.
- Keep `CI_STRICT` in `test:rs`'s `memo_key` so `just ci` never reuses a local `just check` run that skipped io_uring or host-gated tests. Exclude `NEXTEST_PROFILE` (and other verified non-affecting env vars) from `test:rs`'s `memo_key` in `sh/dispatch.sh`, and evaluate `just check` -> `just ci` reuse only when `CI_STRICT` matches (or leave cross-`CI_STRICT` test reuse to per-test `swole test` caching); update `sh/dispatch.test.py` / `sh/rs/select.test.py` accordingly.
- Eliminate `lint-targets`'s `--emit=metadata` double-compile (for example fusing benches/examples compilation with `test:rs`'s feature set and `not kind(bench)` default-filter, or sharing unified feature/artifact keys without losing clippy coverage on benches and examples).
- Measure before-and-after CPU and wall time on a one-line `moq-json` edit for both `just check` and `just check` -> `just ci`, and record the numbers in the PR body.

Public API: none. Wire: none.

## Related

- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - parent dev-loop optimization epic ([#10647](https://github.com/moq-dev/moq/issues/10647))
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.x/quest-task-cache.md) - polyglot `quest.toml` task caching
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.x/swole-test-rollout.md) - content-addressed Rust ELF test caching over `mbx-cache`

## Closes

- [#11163](https://github.com/moq-dev/moq/issues/11163)
