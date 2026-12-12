# [M] Audit the code

## Goal

All repository code (scripts, recipes, flags, config keys, and routes included; dependencies and vendored or generated code excluded) earns its complexity. Look for dead code (unused exports, flags, config keys, routes, recipes; trace reads in code with all real entry points), overbuilt code (duplicate logic by body, single-use layers, abstractions, traits, or generics, needless branching, duplicate message types, largest modules first), lint suppressions (drop each and re-lint on every target), comments that justify workarounds or confusing internals (reshape the code) or encode constraints better held in types, lints, or tests, and calls to deprecated APIs plus this repository's own deprecated public APIs due at the next semver break. Split across parallel subagents and verify findings before acting. Delete dead private code and land simplifications in this PR; remove deprecated public APIs when the release policy allows, else add follow-ups; other public API, flag, route, or feature changes are follow-ups with migration guidance. Record intentionally kept items in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline: 2026-11-23 at `890ea4e531` (before the 0.22.0 cut). `just js dead-code` (`fallow` 3.44.0, 626 entries) passed with 0 issues; all 21 `fallow-ignore-next-line` sites were verified public API members. Previous runs: dead code [moq-dev/moq#6166](https://github.com/moq-dev/moq/pull/6166), simplification [moq-dev/moq#6527](https://github.com/moq-dev/moq/pull/6527), lints [moq-dev/moq#6576](https://github.com/moq-dev/moq/pull/6576).

### Excluded scope and kept baselines

- Decided 2026-11-11 (maintainer, on [moq-dev/moq#8461](https://github.com/moq-dev/moq/pull/8461)): vendored forks keep upstream's surface (`moq-v4l`, `kodecs-vaapi` (formerly `moq-vaapi`, now in moq-dev/kodecs), `kodecs-nvenc` (formerly `moq-nvenc`, now in moq-dev/kodecs) generated `sys`, `kuic::RetryError::into_incoming`, and `kongest::gcc`'s ported WebRTC helpers). `libmoq` keeps its C entry points mirroring `moq-ffi` for outside C callers.
- Kept on purpose: traits with several implementations or device-free test doubles; IETF `RequestWaker` and lite `FetchWake` apart from the queue-once waker; `js/net`'s hand-written subscriber grant checks; separate lite and IETF JS datagram loops; thin Dart, C++, and Swift wrappers; one-line `until_wanted` loops over `Demand::wanted_changed`; `js/net`'s lite version gates mirroring Rust's; hidden deprecated CLI spellings (`--client-*`, `--server-*`, legacy relay auth fields) that fail with migration guidance.

### Check first

- Dead code: tokenize non-vendored Rust crates for `pub` declarations referenced only at their definition (remembering `#[kio::wrapper]` generates non-`poll_` async callers); review `cfg_attr(..., allow(dead_code))` suppressions (e.g. `DmaBuf::new` in `rs/moq-video/src/frame.rs:288`) and `fallow-ignore-next-line` suppressions in `js/`.
- Simplification: codec importers forwarding `demand`/`flush`/`finish`/`abort`/`cut`/`discontinuity`/`seek` (API proposal); largest `moq-net` modules and bindings forwarding layers (lite and IETF `GroupServe` unification was dropped on 2026-12-07).
- Lints: already gated (`allow_attributes_without_reason`, unfulfilled `expect`s across Linux/macOS/Windows, unused `biome-ignore`, ruff `RUF100`, pyright in `py/moq-rs`), so focus on what those miss: Swift warnings in Nightly macOS logs, `typescript-eslint` `no-deprecated`, CARLA pyright, moving crate-wide test `expect(clippy::disallowed_methods)` onto clock-reading items so `set_var`/`remove_var` can move into `clippy.toml` (decided 2026-10-31). Keep `fetch_update` while MSRV is 1.91 and AVFoundation `devicesWithMediaType` while macOS < 14 is supported.

### Test coverage

Carried over from the removed `tests` audit.

Baseline: 2026-11-23 at `890ea4e531` (Nightly `45242597151` `rust-coverage` at `b29b90be29`, measured via `just rs coverage`):
`moq-auth` 98.1%, `moq-mux` 97.7%, `moq-hls` 97.6%, `hang` 97.5%, `moq-net` 96.1%, `kuic` 96.0%, `libmoq` 96.0%, `moq-audio` 95.9%, `moq-gst` 95.7%, `moq-relay` 95.3%, `kongest` 95.0%, `moq-json` 94.4%, `kio` 93.9%, `qmux` 93.6%, `moq-ffi` 93.2%, `moq-rtmp` 93.1%, `moq-webrtc` 93.0%, `moq-tokio` 92.4%, `moq-uring` 89.6%, `moq-cli` 87.2%, `moq-e2ee` 86.2%, `moq-video` 65.3%, `moq-nvenc` 44.9%, `moq-v4l` 17.4%, `moq-vaapi` 12.2%.
In Nightly `45242597151`, `js-coverage` stopped at `js/net` (`lite` 96.7%, `ietf` 94.3%, `origin` 97.8%, `track` 97.9%, `resume` 94.9%) due to a failure in `widened_max_age.test.ts`; the next night's passed, so start from a Nightly whose `js-coverage` covered every package. The flake was fixed by [moq-dev/moq#9607](https://github.com/moq-dev/moq/pull/9607).

Test cost belongs to [audit-cost](/quest/m3/audit-cost.md).

#### Check first

- Start from Nightly's `rust-coverage` and `js-coverage` artifacts (`just rs coverage`, `just js coverage`) rather than re-running the instrumented workspace. Confirm every Nightly test leg (every `rs features` shard, `rs audio-devices`, `js coverage`) passed before calling a file untested.
- Uncovered `pub` functions: walk lcov `DA:` records outside tests/benches/fuzz. At `b29b90be29`, gaps clustered in `moq-ffi` (33 fns: datagram/cancel/error helpers), `libmoq` (20 fns: datagram tracks, session stats), `kuic` (20), `moq-relay` (12), and `moq-auth` (7: HTTP `serve`/`serve_unix`/`client::connect`).
- Bun undercounts a module loaded again with a query suffix; verify JS gaps before acting, and never merge packages into one `bun test` process.
- `just gh check` gates `#[ignore]` tests and other opt-in targets with no CI caller against `sh/gh/test-inventory.allow`.
- Sample `fix` commits since `890ea4e531` for missing regression tests (counting `#[kio::test]`; `d28ba17ddc` BBR3 pacing was the lone non-bench fix without a unit test in the prior 80).
- Check wall-clock sleeps in binding tests (`go/wrapper/moq_test.go:1800` polls goroutine cleanup; `py/moq-ffi/tests/exit_inside_callback.py:49` intentionally releases the GIL).
- Re-check every `.agents/skills/verify-*/SKILL.md` TLA+ model and `js/*/verify/` model against its covered files since its sync commit (decided 2026-11-10).
- Check whether [interop bindings](/quest/0.22.0/interop-bindings.md) and [GPU CI](/quest/m3/gpu-ci.md) landed before re-auditing the tests they own.

## Role

- advice

## Scheduled

- 2026-11-30 - one week after the 2026-11-23 pre-0.22 audit run

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts
