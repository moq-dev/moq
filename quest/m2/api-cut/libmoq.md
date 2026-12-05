# [S] Fix final 0.22.0 libmoq C ABI bugs and inconsistencies

## Goal

Fix reversed callback arguments, wrong zero-initialized track timescale defaults, mismatched audio/video encode signatures, and redundant `*_NOT_FOUND` error codes in `rs/libmoq` before its final `0.22.0` release publishes.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut, confirmed during review of [moq-dev/moq#10678](https://github.com/moq-dev/moq/pull/10678)): ✅ fix all four `libmoq` ABI issues below in `m2` before `0.22.0` publishes `libmoq`'s final line ([cut](/quest/m3/release/cut.md), [c-retire](/quest/m3/release/c-retire.md)), explicitly reversing `BREAKING.md` §1.6's earlier additive-only policy for `libmoq` and accepting breaking callers built against `libmoq-v0.6.28` (rejected: deleting `libmoq.md` to preserve `BREAKING.md` §1.6 additive-only compatibility; taking only compile-time-safe subsets).

Scope (`rs/libmoq`):

1. **Callback argument order (`rs/libmoq/src/bandwidth.rs:375`):**
   - Fix `moq_bandwidth_consumer_changed(consumer, user_data, on_status)` to standard `(consumer, on_status, user_data)` order matching every other `libmoq` callback registration.
2. **Untimed track info default (`rs/libmoq/src/api.rs:802`):**
   - Fix `moq_track_info` zeroed/`NULL` timescale defaulting to microseconds instead of untimed, matching `moq_datagram_info`, `moq-net`, and `moq-ffi` (update docs and tests so timestamped C callers pass an explicit microsecond timescale instead of relying on zero/NULL).
3. **Encode signature alignment (`rs/libmoq/src/audio.rs:414`, `rs/libmoq/src/video.rs:730`):**
   - Align `moq_encode_audio` and `moq_encode_video` parameter shapes and codec configuration types so audio and video encode entry points follow one C convention.
4. **Error code consolidation (`rs/libmoq/src/error.rs`):**
   - Collapse the 10 redundant `*_NOT_FOUND` error codes onto a single `NOT_FOUND` (or minimal protocol-aligned set) so C callers do not switch over 10 aliases for the same condition.

Update `libmoq`'s generated header, C tests, `BREAKING.md` (§1.6), `doc/lib/c`, and `rs/libmoq/MIGRATE.md` (explicitly noting the argument-order swap and `moq_track_info` untimed default change), and run `just test interop --all`.

Public API: breaking in `libmoq` C ABI (list every signature/constant change in `## Impact`). Wire: none.
