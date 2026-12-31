# [S] Fix cross-language JSON, MSF, stats, and FFI wrapper parity gaps ahead of 0.23.0

## Goal

Close the verified cross-language parity, wrapper, and doc bugs found during the `0.23` audit ahead of cutting `0.23.0`:
1. `rs/moq-json` `Window::Consumer` poisons/closes on record-schema errors (`Refused::Record`), matching `js/json`.
2. `js/msf` enforces `Number.MAX_SAFE_INTEGER` on `mpeg2tsMuxRate` and `generatedAt` and ceils fractional `maxGroupDuration` milliseconds on write, matching `rs/moq-msf`.
3. `js/stats` removes the dead `TrafficSchema.dropped.datagrams` field that `rs/moq-net` never populates.
4. Active and frozen FFI wrappers & docs match `0.23` changes: `c/moq` and `cpp/moq` probe tests cover `#14784` (`estimate` / `delay()`), `go/wrapper` `EncoderOutput` exposes `#14813`'s `Preset`, and `doc/lib/c/index.md:72` removes stale pre-0.22 `moq_status_callback` text.

Non-goals: changing `@moq/auth`'s `GrantSchema` expiry behavior (explicitly rejected on [#13835](https://github.com/moq-dev/moq/issues/13835) / `#13845` so expired grants fail fast at the relay instead of triggering 5xx retries); adding new public Rust/JS APIs or changing wire versions; graduating `moq_json`/`moq_msf` to Rattle.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ fix these small parity, wrapper, and doc bugs ahead of `0.23.0` in `0.22.0` (patch-safe fixes).

Steps:

1. **`rs/moq-json` record-error poison parity (`rs/moq-json/src/window/consumer.rs:145-157`)**:
   - When `decoder.decode()` returns `Refused::Record(err)`, permanently poison the consumer state and close/drop its track subscription (mirroring `js/json/src/window/consumer.ts:144-152`) so subsequent polls return an error instead of silently skipping the invalid group and continuing.
   - Add a unit test in `rs/moq-json` confirming polling after `Refused::Record` stays poisoned.
2. **`js/msf` parity (`js/msf/src/catalog.ts:39,123,253,292`)**:
   - Enforce `z.lte(Number.MAX_SAFE_INTEGER)` on `mpeg2tsMuxRate` (`line 39`) and `generatedAt` (`line 123`), matching `rs/moq-msf/src/lib.rs:157,739` and sibling `bitrate`/`jitter`/`delay`/`maxGroupDuration` fields.
   - Ceil fractional `maxGroupDuration` ms on serialization (`Math.ceil`), matching Rust `MillisCeil` (`rs/moq-msf/src/lib.rs:437-445`).
   - Add unit tests in `js/msf` covering `MAX_SAFE_INTEGER + 1` rejection and fractional `maxGroupDuration` rounding.
3. **`js/stats` parity (`js/stats/src/frame.ts:44`)**:
   - Remove dead `datagrams: counter` from `TrafficSchema.dropped` (matching `rs/moq-net/src/stats.rs:455`, where `Traffic::dropped` is `Content { bytes, frames, groups }` and datagrams never contribute) and update `js/stats` tests.
4. **FFI wrapper & C/C++ doc parity**:
   - Add `#14784` video playout delay estimation (`estimate` / `delay()`) assertions to `c/moq/test/probe.c` and `cpp/moq/test/probe.cpp`.
   - Wire `#14813`'s `Preset` field through `go/wrapper/video/video.go:70-83` (`EncoderOutput`) so Go callers aren't silently zero-initializing it (keeping frozen Go compiling and passing tests).
   - Fix `doc/lib/c/index.md:72` to describe `moq_state_callback` / `moq_connection_state` instead of the pre-0.22 `moq_status_callback`, and note in `doc/lib/cpp/index.md:7-13` (if `cpp-v*` has not yet published) that release archives publish starting with the `0.23.0` cut.
5. **Verify**:
   - Run `just rs fast moq-json`, `just js fast msf`, `just js fast stats`, `just check`, and binding probe/Go checks (`just go check` / `just c test` / `just cpp test` where supported).

Public API: none (bug fixes on private `js/stats`, schema validation tightening on `js/msf`, additive Go struct field alignment on `0.23` branch). Wire: none.
