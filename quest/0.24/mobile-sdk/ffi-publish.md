# [M] Bind moq-publish through moq-ffi and active wrappers

## Goal

`rs/moq-ffi` and active native language wrappers (`py/`, `cpp/`, and generated `c/` once published; `go/`, `swift/`, and `kt/` are frozen to bug fixes and compile compatibility) expose the turnkey `publish` (`Broadcast`) layer backed by `rs/moq-publish` (including mute/visible/idle/rotation controls, device handles, status/stats observation, and optional AEC canceller linking with `MoqWatchPlayer`), mirroring `@moq/publish`.

Non-goals: binding `moq-watch` (split into [ffi-watch.md](/quest/0.24/mobile-sdk/ffi-watch.md)), UI views, mobile GPU zero-copy surface handles (parked in [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), new feature wrappers in frozen `go/`/`swift/`/`kt/`, or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `ffi-watch-publish.md` so `moq-watch` FFI bindings ([ffi-watch.md](/quest/0.24/mobile-sdk/ffi-watch.md)) run immediately in parallel with [publish-crate.md](/quest/0.24/mobile-sdk/publish-crate.md) while only `moq-publish` bindings wait on `rs/moq-publish`.

Steps:
- Wire `moq-publish` into `rs/moq-ffi` and expose `MoqPublishBroadcast` (plus config/state/stats/device records, synthetic frame/PCM input, capture controls, mute/visible/idle/rotation toggles, and async status/stats observation) through UniFFI.
- Mirror the new `publish` submodule across active native wrappers (`py/` `moq.publish` and `cpp/` `moq::Publish*`, plus `c/` once generated), keeping frozen `go/`, `swift/`, and `kt/` compiling cleanly without adding new wrapper APIs there.
- If playback is already bound, connect the `MoqWatchPlayer` playback canceller to `MoqPublishBroadcast` and test full-duplex AEC through the active wrappers. Otherwise expose the canceller intake on `MoqPublishBroadcast` for the watch quest to connect and test.
- Verify with cross-language integration tests (`just test interop --all`) publishing a loopback broadcast through the active bindings.

Public API: additive `publish` module in `moq-ffi` and active wrappers (`py/`, `cpp/`). Wire: none.

## Required

- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - Rust publisher engine wrapped by `moq-ffi`

## Related

- [Bind moq-watch through moq-ffi and active wrappers](/quest/0.24/mobile-sdk/ffi-watch.md) - sibling `watch` FFI bindings quest (pairs for full-duplex AEC canceller linking)
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - parked mobile GPU surfaces and AEC handles
