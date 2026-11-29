# [L] Fix moq-ffi and language wrapper breaking APIs, leaks, and default server isolation

## Goal

`moq-ffi` and all five hand-written wrappers (Python, Kotlin, Swift, Go, Dart) have consistent EOF, typed request rejection, full error/retry/protocol classification, non-blocking video encode calls, isolated default server origins, and clean root namespaces before `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Keep `MoqTrackInfo.max_age` and `MoqDelay.max` as `Option<Duration>` where `None` means unlimited (rejected: replacing with an explicit enum).
- ✅ Take all `moq-ffi` breaking API fixes in `m2`, including async video encode/producer methods and non-async `MoqClient::connect` / `MoqMediaCatalogConsumer::subscribe` (rejected: keeping current sync/async signatures; deferring signature breaks to `ffi-exporter`).
- ✅ Fix default server origin isolation, Kotlin `Moq.close()`, Go `ffi.*` leaks, root namespace leaks, and wrapper parity in `m2` (rejected: deferring namespace/parity polish to `m3`; fixing only behavioral bugs).
- Non-breaking bugs (`moq-ffi` corrupt audio decode skipping and C++ `Awaiter` destructor leak) live in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) in `m3`.

Changes:

1. **`moq-ffi` breaking API fixes (`rs/moq-ffi/src/`):**
   - Return `Result<Option<Arc<...>>, MoqError>` (`Ok(None)` on normal close) from `MoqBroadcastRequests::requested_track`, `MoqTrackRequests::requested_fill`, and `MoqDatagramRequests::requested` (`producer.rs`, `datagram.rs`), matching `MoqServer::accept` and `MoqClaim::requested`.
   - Remove the `401 | 403` sentinel in `MoqRequest::reject(code: u16)` (`server.rs`): take a typed enum or separate unauthorized reject method.
   - Add the 4 missing `MoqProtocolKind` variants (`Unsupported`, `ControlTimeout`, `GroupTooLarge`, `Skip`) in `error.rs`, preserve `moq_net::Error::Dropped` so `retry()` returns `MoqRetry::Same`, and delegate `Net`/`Mux`/`Hang`/`TimeOverflow` in `From<moq_audio::Error>` and `From<moq_video::Error>` instead of stringifying them into `Audio`/`Video`.
   - Make `MoqVideoEncoder` and `MoqVideoProducer` methods in `video.rs` `async` (removing `pollster::block_on` on foreign async/UI threads), and remove unneeded `async` from synchronous `MoqClient::connect` (`session.rs`) and `MoqMediaCatalogConsumer::subscribe` (`media.rs`).
2. **Default server origin isolation and wrapper lifecycle fixes:**
   - Stop instantiating a shared `OriginProducer` when `publish` and `consume` are omitted in Python (`py/moq-rs/moq/server.py`), Kotlin (`kt/moq/.../Server.kt`), Go (`go/wrapper/server.go`), and Dart (`dart/moq/lib/src/server.dart`); pass `None`/`nil` through to `MoqServer` so each accepted session is isolated by default (matching Rust and Swift).
   - Fix Kotlin `Moq.close()` (`kt/moq/.../Moq.kt`) to drain gracefully (`shutdown()` + `closed()`) and close native handles instead of calling immediate `session.cancel(0u)` (and ensure Dart `Moq.close()` disposes handles).
   - Unify `Claim` iterator break/cancel behavior across Swift (`Origin.swift`), Kotlin, and Go.
3. **Wrapper API leaks and parity:**
   - Expose `Retry` / `retry()` in Python, Kotlin, Swift, Go, and Dart.
   - Remove raw `ffi.MoqRendition` and `ffi.MoqProtocolError` from Go's public `package moq` API (`go/wrapper/subscribe.go`, `go/wrapper/errors.go`), and rename `IsAuthError` to `IsAuth`.
   - Remove `Audio*`/`Video*` codec exports from root namespaces in Python, Kotlin, Swift, Go, and Dart (`go/wrapper/video` owns `VideoDecodedFrame`/`VideoSurface*`; `py/moq-rs/moq/video.py` exports them); replace Dart's blanket `export 'package:moq_ffi/moq_ffi.dart'` in `dart/moq/lib/moq.dart` with curated exports and wrap `Tokens.set_` as `set`.
   - Fix Python `DatagramProducer.append` argument order (`(timestamp, payload)` matching `moq-ffi` and Go) and wrap `Catalog.timestamp` cleanly; expose full `QuicConfig` on Python and Go `Server` (Dart `ListenOptions.quic` is already owned by [obs-and-dart-polish](/quest/m3/obs-and-dart-polish.md)).

Public API: breaking in `moq-ffi`, Python `moq-rs`, Kotlin `moq`, Swift `Moq`, Go `wrapper`, and Dart `moq`. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - preserves hand-written wrapper APIs across the post-0.22 exporter switch
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - corrupt audio decode skip and C++ Awaiter leak
- [Binding server helpers observe session errors and describe close truthfully](/quest/m3/serve-session-errors.md) - Python `Server.serve()` task exceptions
- [Fix OBS token-refusal races, empty-frame EOF, and Dart QuicConfig option](/quest/m3/obs-and-dart-polish.md) - Dart `ListenOptions.quic`
