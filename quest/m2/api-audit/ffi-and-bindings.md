# [L] Fix moq-ffi and language wrapper breaking APIs, leaks, and default server isolation

## Goal

`moq-ffi` and all five hand-written wrappers (Python, Kotlin, Swift, Go, Dart) have consistent EOF, typed request rejection, full error/retry/protocol classification, non-blocking video encode calls, isolated default server origins, and clean root namespaces before `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Keep `MoqTrackInfo.max_age` and `MoqDelay.max` as `Option<Duration>` where `None` means unlimited (rejected: replacing with an explicit enum).
- ✅ Take all `moq-ffi` breaking API fixes in `m2`, including async video encode/producer methods (rejected: keeping current sync video signatures; deferring signature breaks to `ffi-exporter`).
- Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9920](https://github.com/moq-dev/moq/pull/9920)): ✅ Keep `MoqClient::connect` async, and keep `MoqMediaCatalogConsumer::subscribe` async resolving track info on the subscribed catalog (mirroring `moq_mux::catalog::Subscribing`: construct the consumer first so its subscription starts, then await `track.info().await?` without adding an extra round trip) so a refused or missing catalog fails at subscribe time like `subscribe_track`, `MoqMediaTrackConsumer::subscribe`, `MoqAudioConsumer::subscribe`, and `MoqVideoConsumer::subscribe` (reversing the 2026-11-28 decision to make them sync; rejected: making `connect` sync; making catalog subscribe sync).
- ✅ Fix default server origin isolation, Kotlin `Moq.close()`, Go `ffi.*` leaks, root namespace leaks, and wrapper parity in `m2` (rejected: deferring namespace/parity polish to `m3`; fixing only behavioral bugs).
- Non-breaking bugs (`moq-ffi` corrupt audio decode skipping and C++ `Awaiter` destructor leak) live in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) in `m3`.

Changes:

1. **`moq-ffi` breaking API fixes (`rs/moq-ffi/src/`):**
   - Return `Result<Option<Arc<...>>, MoqError>` (`Ok(None)` on normal close) from `MoqBroadcastRequests::requested_track`, `MoqTrackRequests::requested_fill`, and `MoqDatagramRequests::requested` (`producer.rs`, `datagram.rs`), matching `MoqServer::accept` and `MoqClaim::requested`.
   - Remove the `401 | 403` sentinel in `MoqRequest::reject(code: u16)` (`server.rs`): take a typed enum or separate unauthorized reject method.
   - Add the 4 missing `MoqProtocolKind` variants (`Unsupported`, `ControlTimeout`, `GroupTooLarge`, `Skip`) in `error.rs`, preserve `moq_net::Error::Dropped` so `retry()` returns `MoqRetry::Same`, and delegate `Net`/`Mux`/`Hang`/`TimeOverflow` in `From<moq_audio::Error>` and `From<moq_video::Error>` instead of stringifying them into `Audio`/`Video`.
   - Make `MoqVideoEncoder` and `MoqVideoProducer` methods in `video.rs` `async` (removing `pollster::block_on` on foreign async/UI threads) with an explicit in-flight bound of one pending `write`/`encode` per producer/encoder (rejecting a second concurrent call with an error so unawaited camera callbacks cannot queue unbounded multi-MB raw frames). Keep `MoqClient::connect` (`session.rs`) `async`, and keep `MoqMediaCatalogConsumer::subscribe` (`media.rs`) `async` mirroring `moq_mux::catalog::Subscribing` (start `hang::catalog::Consumer::new` first, then resolve `track.info().await?`).
2. **Default server origin isolation and wrapper lifecycle fixes:**
   - Stop instantiating a shared `OriginProducer` when `publish` and `consume` are omitted in Python (`py/moq-rs/moq/server.py`), Kotlin (`kt/moq/.../Server.kt`), Go (`go/wrapper/server.go`), and Dart (`dart/moq/lib/src/server.dart`); pass `None`/`nil` through to `MoqServer` so each accepted session is isolated by default (matching Rust and Swift). Remove `Server.route()` from those wrappers (callers pass an explicit `publish` `OriginProducer` and register routes on it directly) and update wrapper tests and shipped examples (`kt/moq/.../SmokeTest.kt:970`, `py/moq-rs/README.md:93`, `py/moq-rs/examples/serve_clock.py:23`).
   - Keep Kotlin `Moq.close()` (`kt/moq/.../Moq.kt`) immediate (do not block `AutoCloseable.close` on a suspending drain, which risks Android ANRs); ensure `close()` releases all native handles cleanly and leave graceful drain to `suspend fun shutdown()` + `closed()` (and ensure Dart `Moq.close()` disposes handles).
   - Unify `Claim` iterator break/cancel behavior across Swift (`Origin.swift`), Kotlin, and Go.
3. **Wrapper API leaks and parity:**
   - Expose `Retry` / `retry()` in Python, Kotlin, Swift, Go, and Dart.
   - Remove raw `ffi.MoqRendition` and `ffi.MoqProtocolError` from Go's public `package moq` API (`go/wrapper/subscribe.go`, `go/wrapper/errors.go`), and rename `IsAuthError` to `IsAuth`.
   - Remove `Audio*`/`Video*` codec exports from root namespaces in Python, Kotlin, Swift, Go, and Dart (`go/wrapper/video` owns `VideoDecodedFrame`/`VideoSurface*`; `py/moq-rs/moq/video.py` exports them); replace Dart's blanket `export 'package:moq_ffi/moq_ffi.dart'` in `dart/moq/lib/moq.dart` with curated exports and wrap `Tokens.set_` as `set`.
   - Wrap Python `Catalog.timestamp` cleanly and expose full `QuicConfig` on Python and Go `Server` (Dart `ListenOptions.quic` is already owned by [obs-and-dart-polish](/quest/m3/obs-and-dart-polish.md)). Keep Python `DatagramProducer.append(payload, *, timestamp)` as-is (`timestamp` is keyword-only and matches `json.append`).

Public API: breaking in `moq-ffi`, C++/OBS callers, Python `moq-rs`, Kotlin `moq`, Swift `Moq`, Go `wrapper`, and Dart `moq` (including removing `Server.route()` from Python/Kotlin/Go/Dart wrappers). Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter.md) - preserves hand-written wrapper APIs across the post-0.22 exporter switch
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - corrupt audio decode skip and C++ Awaiter leak
- [Binding server helpers observe session errors and describe close truthfully](/quest/m3/serve-session-errors.md) - Python `Server.serve()` task exceptions
- [Fix OBS token-refusal races, empty-frame EOF, and Dart QuicConfig option](/quest/m3/obs-and-dart-polish.md) - Dart `ListenOptions.quic`
