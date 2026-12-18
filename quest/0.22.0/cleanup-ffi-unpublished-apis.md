# [S] Clean up unpublished FFI and binding APIs (MoqTokenWatch, Go iterators, libmoq shim)

## Goal

Before the `0.22.x` patch release, `MoqTokenWatch` matches `MoqGrantConsumer`'s pull contract without spawning a duplicate watch, Go's `TokenWatch` and `GrantConsumer` expose `All(ctx)` iterators matching the rest of `go/wrapper`, `rs/libmoq` drops its outlier `moq_decode_audio_read_format` C ABI shim, and `rs/moq-ffi/CHANGELOG.md` documents all unreleased additions.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ align `MoqTokenWatch` ([moq-dev/moq#11911](https://github.com/moq-dev/moq/pull/11911)) with `MoqGrantConsumer`, add Go `All(ctx)` iterators on `TokenWatch` & `GrantConsumer`, drop `rs/libmoq`'s `moq_decode_audio_read_format` shim ([moq-dev/moq#11826](https://github.com/moq-dev/moq/pull/11826)), and update `rs/moq-ffi/CHANGELOG.md` (rejected: leaving `MoqTokenWatch` / `libmoq` shim divergent; deferring to `0.23`).

Steps:
- **`MoqTokenWatch` pull contract (`rs/moq-ffi/src/auth.rs` + wrappers)**: align `MoqTokenWatch` with `MoqGrantConsumer` (`status()` for current snapshot + `changed()` for strictly later updates, holding `peek` + eager `changed: Polled<TokenWatch>` and dropping `Cursor::Pending` instead of lazily cloning a second watch on first wait), updating Python (`py/moq-rs/moq/session.py`), Kotlin (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Flows.kt`), Swift (`swift/Sources/Moq/Auth.swift`), Go (`go/wrapper/session.go`), and `c/moq/test/probe.c` consistently.
- **Go `All(ctx)` iterators (`go/wrapper/session.go`)**: add `All(ctx context.Context) iter.Seq2[TokenStatus, error]` on `TokenWatch` and `All(ctx context.Context) iter.Seq2[Grant, error]` on `GrantConsumer` (matching the 19 other stream types in `go/wrapper`), with unit tests.
- **Drop `rs/libmoq` outlier shim (`rs/libmoq/src/audio.rs`, `src/api.rs`, `c-tests/audio-decode-output.c`)**: remove unpublished `moq_decode_audio_read_format` and `moq_audio_read_format` (`rs/libmoq` is retiring in `0.23`, and `#11130`, `#11911`, `#12360` all skipped `libmoq`).
- **Changelog (`rs/moq-ffi/CHANGELOG.md`)**: record `#11911` (`MoqTokens::watch` / `MoqTokenWatch`) and `#11130` (`MoqSession::consume_broadcast`) under `## [Unreleased]`.
- Verify `just api-diff --deny --changed=origin/release ffi` (or Rust/FFI header checks) and binding tests pass cleanly.

Public API: reshapes unpublished `MoqTokenWatch`, adds Go `All(ctx)` iterators, and removes unpublished `moq_decode_audio_read_format` from `libmoq`. Wire: none.
