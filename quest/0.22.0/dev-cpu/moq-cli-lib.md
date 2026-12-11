# [S] Extract rs/moq-cli/src/lib.rs to eliminate double CLI compilation

## Goal

Move `rs/moq-cli`'s implementation from the `moq` binary crate root (`src/main.rs`) into `rs/moq-cli/src/lib.rs` behind a thin `src/main.rs` entry point so Cargo compiles and links `moq-cli` once during `cargo nextest` instead of compiling both `moq "bin"` and `moq "bin" (test)` separately (saving ~60-125 unit-seconds per `moq-cli` build, with zero CLI behavior or public-API break).

Non-goals: stabilizing a public library API for `moq-cli` (keep `lib.rs` `#[doc(hidden)]` or minimal internal entry points for `main.rs` and integration tests, or keep `moq-cli` focused as an application crate); changing CLI flags, subcommands, or binary packaging.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Extract `rs/moq-cli/src/lib.rs` now (patch-safe) alongside updating `moq-wire` to split `moq-lite` and `moq-ietf` in `0.23`, relying on `kodecs-mpegts` to shrink `moq-mux` rather than splitting `moq-mux` non-TS containers (rejected: skipping `moq-lite`/`moq-ietf` split; splitting `moq-mux` non-TS containers).

Baseline (2026-12-10 audit of `cargo-timings` from runs `48681438527` and `48662832826`):

- `moq-cli` has only a `bin` target (`moq`), so `cargo nextest run --tests` compiles and links the entire 28,796-LOC crate **twice**: once as `moq "bin"` (30.6-64.9s, required by `tests/integration` via `CARGO_BIN_EXE_moq`) and once as `moq "bin" (test)` (25.0-62.6s, for unit tests inside `src/`).

Implementation steps:

1. Introduce `rs/moq-cli/src/lib.rs` holding the existing modules and a single `pub fn run()` / `pub async fn main()` entry point (marked `#[doc(hidden)]` so `moq-cli` does not commit to an unstable Rust library API while staying clean under `cargo doc -D warnings` and `just api-diff --deny`).
2. Slim `rs/moq-cli/src/main.rs` down to calling `moq_cli::run()` (keeping any process-level allocator/tracing setup identical).
3. Update `rs/Cargo.nix` (`just rs cargo-nix`), `rs/justfile`'s `play` recipe (`--bins` -> `--lib` or `--tests` so `moq-cli`'s unit tests still run under `just rs play`), and `sh/rs/select.sh` / `just rs windows-test` if any filter names `--bin moq` for unit tests (`devices::tests::video_enumeration_after_wasapi` in `rs/justfile:150`).
4. Verify: confirm identical unit + integration test counts across default, `play,openh264`, and `capture` features, confirm `just api-diff --deny` passes cleanly, and record before/after `cargo-timings` unit-seconds and wall time for `cargo nextest run -p moq-cli --no-run`.

Public API: none (`moq-cli` remains a binary crate with a `#[doc(hidden)]` internal library entry point). Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/m3/moq-wire-crate.md) - companion `0.23` split of `moq-net` into `moq-model` + `moq-lite` + `moq-ietf` + `moq-wire`
