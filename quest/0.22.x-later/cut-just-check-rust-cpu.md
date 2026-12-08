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
- **`memo_key` invalidation** (`sh/dispatch.sh:610`): hashes all exported env vars including `NEXTEST_PROFILE` and `CI_STRICT`, forcing `test:rs` to re-run on `just check` -> `just ci` even though `[profile.ci]` in `.config/nextest.toml:91-95` only relaxes `slow-timeout` (30s -> 60s) and sets `failure-output = "immediate-final"`.

Implementation guidance:
- Put `rs`, `rs_cross`, and `carla_bridge` on one shared `lane=rust` in `sh/dispatch.sh` (verify against `CHECK_JOBS=1` with `CHECK_TIMES`), bound `TOKIO_WORKER_THREADS` in test runs where helpful, and ensure concurrent Cargo invocations do not oversubscribe host cores.
- Gate `rs_cross`, `send-depth`, and isolated feature lints (`no-async`, `net-fuzz`, `media-defaults`, `frame-drop`) on `CI_STRICT` (matching `cargo doc`) so local `just check` stays lean while `just ci` (`.githooks/pre-push`) and `queue-build.yml` enforce the full set. Note: unlike moving `send-depth` to Nightly (reversed in `quest/m3/ci/README.md:162-166`), `CI_STRICT` still gates every merge.
- Exclude `NEXTEST_PROFILE` (and `CI_STRICT` for `test:rs`, where `CI_STRICT` does not change the test set) from `test:rs`'s `memo_key` in `sh/dispatch.sh` so `just check` followed by `just ci` reuses passing `test:rs` runs; update `sh/dispatch.test.py` / `sh/rs/select.test.py` accordingly.
- Eliminate `lint-targets`'s `--emit=metadata` double-compile (for example fusing benches/examples compilation with `test:rs`'s feature set and `not kind(bench)` default-filter, or sharing unified feature/artifact keys without losing clippy coverage on benches and examples).
- Measure before-and-after CPU and wall time on a one-line `moq-json` edit for both `just check` and `just check` -> `just ci`, and record the numbers in the PR body.

Public API: none. Wire: none.

## Related

- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - parent dev-loop optimization epic ([#10647](https://github.com/moq-dev/moq/issues/10647))
- [Adopt swole's fast linker and test runner, and quest's cached polyglot checks](/quest/m4/dev-loops/adopt-swole-runner.md) - future `swole test` adoption
- [Scope Rust checks on cfg(test)-only source edits](/quest/0.22.x-later/rs-select-cfg-test-src.md) - orthogonal `select.sh` narrowing

## Closes

- [#11163](https://github.com/moq-dev/moq/issues/11163)
