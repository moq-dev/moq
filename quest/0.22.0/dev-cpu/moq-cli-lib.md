# [S] Eliminate double compilation of rs/moq-cli in test builds

## Goal

Eliminate Cargo's double compilation of `rs/moq-cli` during `cargo nextest` (`moq "bin"` + `moq "bin" (test)` = ~60-125 unit-seconds per `moq-cli` build) by prototyping and measuring a single-compile layout where `moq-cli`'s core compiles once (`test = false` on the library and binary targets, with unit tests moved to an external `tests/` target linking that single compiled `rlib`), shipping the refactor only if the prototype demonstrates a real wall/CPU reduction without adding a public library API surface.

Non-goals: stabilizing a public library API for `moq-cli` (any internal `lib.rs` stays `#[doc(hidden)]`, or an unpublished internal crate `rs/moq-cli-core` / `test = false` layout is used so `moq-cli` does not commit to a public Rust library contract); changing CLI flags, subcommands, or binary packaging.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Eliminate `rs/moq-cli`'s double compilation now (patch-safe) alongside updating `moq-wire` to split `moq-wire-lite` and `moq-wire-ietf` in `0.23`, relying on `kodecs-mpegts` to shrink `moq-mux` rather than splitting `moq-mux` non-TS containers (rejected: skipping the `lite`/`ietf` split; splitting `moq-mux` non-TS containers).

Baseline (2026-12-10 audit of `cargo-timings` from runs `48681438527` and `48662832826`):

- `moq-cli` has only a `bin` target (`moq`), so `cargo nextest run --tests` compiles and links the entire 28,796-LOC crate **twice**: once as `moq "bin"` (30.6-64.9s, required by `tests/integration` via `CARGO_BIN_EXE_moq`) and once as `moq "bin" (test)` (25.0-62.6s, for unit tests inside `src/`).
- Note: simply moving `src/main.rs` into `src/lib.rs` while leaving `#[cfg(test)]` unit tests inside `src/` would **not** eliminate the double compile, because Cargo still compiles `moq_cli (lib)` (for the `moq` bin) and `moq_cli (lib test)` (with `cfg(test)`) separately. Eliminating the second compile requires `test = false` on both the library and binary targets and hosting the tests in `tests/` (linking the single compiled `rlib`), or keeping private white-box unit tests inside small helper modules while moving the rest out.

Implementation steps:

1. **Prototype and measure first**: benchmark `cargo nextest run -p moq-cli --no-run --timings` (warm dependencies, cold `moq-cli`) on a throwaway prototype comparing today's `bin` + `bin (test)` layout against a single-compile layout (`lib.test = false` + `bin.test = false`, moving unit tests into `tests/` against `#[doc(hidden)]` internal hooks). If the prototype fails to cut `moq-cli` compile+link unit-seconds meaningfully (e.g., if `#[cfg(test)]`-only white-box tests force too much duplication or linking offsets the gain), close the quest as not worth its cost and report the measurements.
2. **Refactor if the prototype wins**:
   - Move `rs/moq-cli`'s implementation into `rs/moq-cli/src/lib.rs` (marked `#[doc(hidden)]`, `doc = false`, `test = false`) with a thin `src/main.rs` (`test = false`) calling `moq_cli::run()`.
   - Move `moq-cli`'s unit tests into `rs/moq-cli/tests/` (grouped into the existing integration binary or one `tests/unit.rs` harness so Cargo links one test binary against the single compiled `rlib` instead of recompiling all 28.8k LOC with `cfg(test)`).
   - Update `rs/Cargo.nix` (`just rs cargo-nix`), `rs/justfile`'s `play` recipe (`--bins` -> `--test <unit-target>` so `moq-cli`'s `play` unit tests still run), `rs/justfile:150` (`windows-test` `devices::tests::video_enumeration_after_wasapi` target flag), and `sh/gh/nightly.sh:131` (which selects `--bin moq` to run `benchmark_stream_import` from `rs/moq-cli/src/publish.rs` and record its JUnit entry).
3. **Verify**: confirm identical unit + integration test counts across default, `play,openh264`, and `capture` features, confirm `just api-diff --deny` passes cleanly, and record before/after `cargo-timings` unit-seconds and wall time in `## Validation`.

Public API: none (`moq-cli` remains a binary crate with no public Rust library API). Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/m3/moq-wire-crate.md) - companion `0.23` split of `moq-net` into `moq-net` + `moq-wire-lite` + `moq-wire-ietf` + `moq-wire`
