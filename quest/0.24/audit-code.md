# [M] Audit the code

## Goal

All repository code (scripts, recipes, flags, config keys, and routes included; dependencies and vendored or generated code excluded) earns its complexity. Look for dead code (unused exports, flags, config keys, routes, recipes; trace reads in code with all real entry points), overbuilt code (duplicate logic by body, single-use layers, abstractions, traits, or generics, needless branching, duplicate message types, largest modules first), lint suppressions (drop each and re-lint on every target), comments that justify workarounds or confusing internals (reshape the code) or encode constraints better held in types, lints, or tests, and calls to deprecated APIs plus this repository's own deprecated public APIs due at the next semver break. Split across parallel subagents and verify findings before acting. Delete dead private code and land simplifications in this PR; remove deprecated public APIs when the release policy allows, else add follow-ups; other public API, flag, route, or feature changes are follow-ups with migration guidance. Record intentionally kept items in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline: [2026-12-20 audit](https://github.com/moq-dev/moq/pull/12768). `just js dead-code` (Fallow 3.59.1, 721 entries) reported no issues. Stale suppressions and unlisted binaries now fail the check. Check type-aware diagnostics as well as the exit status. With and without built declarations the scan found 97 uses and 7 preserved contracts. Keep best-effort analysis while `--type-aware-require complete` rejects dynamic member access (inspect `--format json` under `_meta.type_aware.queries`).

### Excluded scope and kept baselines

- Decided 2026-11-11 (maintainer, on [moq-dev/moq#8461](https://github.com/moq-dev/moq/pull/8461)): vendored forks keep upstream's surface (`moq-v4l`, `kodecs-vaapi` (formerly `moq-vaapi`, now in moq-dev/kodecs), `kodecs-nvenc` (formerly `moq-nvenc`, now in moq-dev/kodecs) generated `sys`, `kuic::RetryError::into_incoming`, and `kongest::gcc`'s ported WebRTC helpers). `libmoq` keeps its C entry points mirroring `moq-ffi` for outside C callers.
- Kept on purpose: traits with several implementations or device-free test doubles; IETF `RequestWaker` and lite `FetchWake` apart from the queue-once waker; `js/net`'s hand-written subscriber grant checks; separate lite and IETF JS datagram loops; thin Dart, C++, and Swift wrappers; one-line `until_wanted` loops over `Demand::wanted_changed`; `js/net`'s lite version gates mirroring Rust's; hidden deprecated CLI spellings (`--client-*`, `--server-*`, legacy relay auth fields) that fail with migration guidance.

### Check first

- Dead code: tokenize non-vendored Rust crates for `pub` declarations referenced only at their definition (remembering `#[kio::wrapper]` generates non-`poll_` async callers); review conditional `dead_code` suppressions and `fallow-ignore-next-line` suppressions in `js/`.
- Simplification: codec importers forwarding `demand`/`flush`/`finish`/`abort`/`cut`/`discontinuity`/`seek` (API proposal); largest `moq-net` modules and bindings forwarding layers (lite and IETF `GroupServe` unification was dropped on 2026-12-07).
- Lints: already gated (`allow_attributes_without_reason`, unfulfilled `expect`s across Linux/macOS/Windows, unused `biome-ignore`, ruff `RUF100`, pyright in `py/moq-rs`), so focus on what those miss: Swift warnings in Nightly macOS logs, `typescript-eslint` `no-deprecated`, CARLA pyright, moving crate-wide test `expect(clippy::disallowed_methods)` onto clock-reading items so `set_var`/`remove_var` can move into `clippy.toml` (decided 2026-10-31). Keep AVFoundation `devicesWithMediaType` while macOS < 14 is supported.

### Test coverage

Carried over from the removed `tests` audit.

[Weekly on 2026-12-20](https://github.com/moq-dev/moq/actions/runs/50650828222) at [the coverage revision](https://github.com/moq-dev/moq/commit/b0e333cfd6d800a5e647ff4bd24ba13d4a3f30df) passed both coverage jobs. [Nightly](https://github.com/moq-dev/moq/actions/runs/50628006375) passed the five Rust feature shards and audio devices. Line coverage to compare:

- Rust: `moq-video` 66.9%, `moq-cli` 78.8%, `moq-e2ee` 85.4%, `moq-uring` 89.4%, `moq-ffi` 93.5%, `moq-net` 94.3%, `moq-relay` 95.5%, `libmoq` 96.0%, `kuic` 96.1%, `moq-mux` 97.7%, `moq-auth` 97.9%.
- JS: `ui` 6.9%, `common` 74.5%, `browser` 90.7%, `publish` 91.6%, `watch` 94.3%, `net` 97.2%. Check real browser coverage separately.

Test cost belongs to [audit-cost](/quest/0.24/audit-cost.md).

#### Check first

- Start from Weekly's `rust-coverage` and `js-coverage` artifacts (`just rs coverage`, `just js coverage`) rather than re-running the instrumented workspace. Confirm Nightly's `rs features` shards and `rs audio-devices` and Weekly's `js coverage` passed before calling a file untested.
- Uncovered `pub` functions: walk lcov `DA:` records outside tests/benches/fuzz.
- Bun undercounts a module loaded again with a query suffix; verify JS gaps before acting, and never merge packages into one `bun test` process.
- `just gh check` gates `#[ignore]` tests and other opt-in targets with no CI caller against `sh/gh/test-inventory.allow`.
- Sample `fix` commits since `71450c60fa` for missing regression tests (count `#[kio::test]`).
- Check wall-clock sleeps in binding tests (`go/wrapper/moq_test.go:2042` polls goroutine cleanup; `py/moq-ffi/tests/exit_inside_callback.py:49` intentionally releases the GIL).
- Re-check every `.agents/skills/verify-*/SKILL.md` TLA+ model and `js/*/src/{flow,failover}.test.ts` model against its covered files since its sync commit (decided 2026-11-10).
- Follow the [stale-copy recovery](/quest/0.22.0/formal-invariants/moq-net-stale-recover.md), [resume reader](/quest/0.22.0/formal-invariants/moq-net-one-track-feed.md), and [failover chain](/quest/0.22.0/formal-invariants/moq-net-failover-chain.md) model replacements and [warm route selection](/quest/0.23/cache-routing/select.md) through retirement of the TLA+ models. Watch flow covers cold selection. Check rendition holds separately.
- Check whether [GPU CI](/quest/m3/gpu-ci.md) landed before re-auditing the tests it owns.

## Role

- advice

## Scheduled

- 2026-12-27 - one week after the previous run

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - next cycle
