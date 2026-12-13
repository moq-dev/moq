# [S] Fix ARM vst3.rs clippy casts and build test_plugins in rs features test

## Goal

Nightly's `Gate`, `features / Features (rs features lint)`, and `features / Features (rs features test)` pass on `ubuntu-24.04-arm`: `rs/moq-audio/src/filter/plugin/host/vst3.rs` compiles cleanly under `clippy --all-targets --all-features -- -D warnings` on both `aarch64` (`c_char = u8`) and `x86_64` (`c_char = i8`), and `just rs features test` builds `moq-audio`'s `test_plugins` fixture before running nextest so all 14,881 workspace tests execute instead of aborting early.

## Plan

Culprit: [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) added out-of-process CLAP/VST3 plugin hosting to `moq-audio`.

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`):

1. `Gate` and `features / Features (rs features lint)` on `ubuntu-24.04-arm` fail with `clippy::unnecessary_cast` (`u8` -> `u8`) at `rs/moq-audio/src/filter/plugin/host/vst3.rs:323` (`cid[index] as u8`) and `rs/moq-audio/src/filter/plugin/host/vst3.rs:330` (`char as u8`). Replace the raw `as u8` casts with a portable conversion (such as `u8::from` / `i8::cast_unsigned` via a small target-agnostic helper or `#[expect(clippy::unnecessary_cast)]` only if no cleaner typed conversion works across signed and unsigned `c_char`, preferring a typed conversion that produces zero warnings on both `x86_64` and `aarch64`).
2. `features / Features (rs features test)` fails `filter::plugin::host::clap::tests::half_halves_stereo_and_mono` at `rs/moq-audio/src/filter/plugin/host.rs:218:5`:
   ```
   .../debug/examples/libtest_plugins.so is missing: build it with `cargo build -p moq-audio --example test_plugins`
   warning: 11944/14881 tests were not run due to test failure
   ```
   Build the `test_plugins` example in `rs/justfile`'s `features` `test` arm (around line 360) before invoking `cargo nextest run --locked --workspace --all-targets --all-features` — matching however `just rs test` already builds it (or factoring the shared fixture build helper so no test recipe forgets it).

Reproduce locally with `just rs features lint` (and `cargo clippy --target aarch64-unknown-linux-gnu` or `c_char = u8` check) and `just rs features test` in a clean target directory.

Public API: none. Wire: none.

## Related

- [Add diff-scoped cross-OS action smoke and ARM/release guards to main's merge queue](/quest/0.22.0/ci/queue-shift-left-guards.md) - catches future `c_char`/ARM cast breaks pre-merge
