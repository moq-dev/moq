# [S] Fix moq-video encoder probe-log test races under cargo test

## Goal

Eliminate the shared probe-log test races in `rs/moq-video` so `cargo test -p moq-video --lib --features v4l2` (and all other feature combinations) passes 200 consecutive runs without flakes across `encode::producer::test::{unwatched_writes_never_open_an_encoder,unwatched_rung_writes_never_open_an_encoder,a_failed_resume_waits_a_retry_step}` and `encode::encoder::external_tests::refuses_external_frame_on_an_encoder_without_that_device`.

Non-goals: relying on nextest process isolation as a workaround, relaxing test assertions, or changing public `moq-video` APIs.

## Plan

Decided 2026-12-30 (maintainer, `/quest-plan` 24h repository audit of [#15005](https://github.com/moq-dev/moq/issues/15005)): ✅ plan a `[S]` `0.22.0` test-isolation fix closing `#15005`.

Verified root cause on `main`:

- `rs/moq-video/src/encode/encoder.rs:1066-1075` (`external_tests::refuses_external_frame_on_an_encoder_without_that_device`) opens `Backend::Named("probe".into())` **without holding `probe::exclusive()`**, racing directly against `rs/moq-video/src/encode/backend/probe.rs`'s process-global `LOG`, `FAIL_OPENS`, `BITRATES`, `REFUSE`, and `LOSE_TAIL` statics (causing both `Encoder::new(&config).unwrap()` failures when another test sets `FAIL_OPENS` and stray `"open"`/`"drop"` events in `LOG` while producer tests assert on `LOG`).
- Audit every test in `rs/moq-video/src/encode/` that opens any `probe*` backend (`probe`, `probe-nocut`, `probe-minimum`, `probe-pipelined`) or touches probe state:
  1. Ensure no test can open a probe backend without isolation: preferably make probe state scoped per test instance (or require a token / scope passed through test-only config or thread/instance registration) rather than relying on callers remembering `probe::exclusive()`, so the bug class becomes unrepresentable under `cargo test`.
  2. Verify every spawned encoder/codec thread drops and joins before the test's probe scope ends, so delayed background `drop` events cannot leak into the next test.
- Verification: run the compiled `cargo test -p moq-video --lib --features v4l2` binary 200 times consecutively (and verify `default`, `vaapi`, and `v4l2,vaapi` feature sets plus `just check` and `just ci`) with 0 failures.

Public API: none. Wire: none.

## Closes

- [#15005](https://github.com/moq-dev/moq/issues/15005)
