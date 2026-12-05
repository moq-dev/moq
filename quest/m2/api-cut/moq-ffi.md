# [M] Clean up moq-ffi and language wrappers before 0.22.0

## Goal

Cut unused `moq_client_defaults()`, unify backend/sample-format types, add `Unknown` variants to closed FFI enums, validate JSON producer `(broadcast, track)` ownership, align standalone encoders, add missing `close()`/`cancel()` methods on handles, and fix remaining wrapper parity gaps across Python, Swift, Kotlin, Go, Dart, and C++ before `0.22.0` freezes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all `moq-ffi` and language-wrapper cleanups in `m2`, aligning (not cutting) standalone `MoqAudioEncoder` and `MoqVideoEncoder` (rejected: cutting standalone encoders; deferring `close()` and wrapper parity to `m3`; `libmoq` only in `m2`).

Preserved prior settled decisions (do not reopen here):
- `MoqDelay.max` and `MoqTrackInfo.max_age` keep `Option<Duration>` + `moq_subscription_defaults()` (zero-default moves to the `rust2` exporter in [ffi-exporter](/quest/m3/ffi-exporter.md); enum rejected 2026-11-28).
- `MoqError`'s variant set stays as decided 2026-11-16 ([ffi-exporter](/quest/m3/ffi-exporter.md)).
- Dart `ListenOptions` missing `QuicConfig` is tracked in [obs-and-dart-polish](/quest/m3/obs-and-dart-polish.md), and Dart `Server.close()` missing `dispose()` is tracked in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md).

Scope (`rs/moq-ffi`, `py/`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/`):

1. **Cut unused `moq_client_defaults()`** (unused by all 5 hand-written wrappers).
2. **Align standalone `MoqAudioEncoder` and `MoqVideoEncoder`:**
   - Unify bitrate integer width (`u32` vs `u64`), align sync vs async constructor/encode conventions, and add the missing Go `audio.Encoder.Close()` method (keeping `MoqAudioEncoderFinished` name intact until [ffi-exporter](/quest/m3/ffi-exporter.md) reverts it to `MoqAudioEncoderFinish`).
3. **Open-set & type consolidation (per `rs/moq-ffi/AGENTS.md`):**
   - Merge identical `MoqVideoEncoderBackend` and `MoqVideoDecoderBackend` into one `MoqVideoBackend` type across FFI and all wrappers.
   - Convert `MoqAudioSampleFormat` into an immutable object matching `MoqVideoPixelFormat`.
   - Add `Unknown` variants to closed FFI enums: `MoqAudioRead`, `MoqVideoRead`, `MoqMediaRead`, `MoqConnectionPhase`, `MoqAnnounceEvent`, and `MoqJsonWindowEvent`.
4. **Ownership validation (`rs/moq-ffi/src/json.rs:189,362`):**
   - Validate that `track` belongs to `broadcast` in `MoqJsonSnapshotProducer::new` and `MoqJsonStreamProducer::new` (failing loud instead of silently corrupting the wrong broadcast's catalog).
5. **Handle lifecycle & wrapper parity:**
   - Add `close()` / `cancel()` on `MoqReservation`, `MoqViewer`, `MoqVideoDecodedFrame`, `MoqFill`, and `MoqTrackDemand` (adding methods on existing FFI objects counts as a break after `0.22.0` publishes).
   - Align `AudioConsumer::subscribe` and `VideoConsumer::subscribe` with `MoqMediaTrackConsumer`, align Go `ServerConfig`, and wire `implementation` passthrough consistently across Python, Go, Swift, and Dart.

Update every language wrapper, regenerate bindings, and run `just test interop --all`.

Public API: breaking in `moq-ffi` and Python, Swift, Kotlin, Go, Dart, and C++ wrappers (list every rename/removal/addition in `## Impact`). Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - subsequent post-cut binding generator switch
- [Non-breaking Rust and FFI fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) - owns Dart `Server.close()` `dispose()` leak
