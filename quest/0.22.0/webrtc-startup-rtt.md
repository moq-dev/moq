# [XS] Enable DTLS version auto-selection and zero-lag live joins in moq-webrtc

## Goal

`moq-webrtc` negotiates DTLS 1.3 automatically when supported by the peer (saving 1 startup RTT while keeping DTLS 1.2 fallback) and subscribes egress live tracks with `min: Some(Duration::ZERO)` instead of `min: Some(MAX_DELAY)` so WHEP viewers join at the live edge rather than replaying up to 100 ms of cached media.

Non-goals: changing public `moq-webrtc` configuration types, ICE pacing, or WHIP/WHEP HTTP semantics.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ switch `moq-webrtc` to DTLS `Auto` and zero-lag live-edge joins alongside auth key-caching (rejected: auth key-caching only while keeping DTLS 1.2 pinned; skipping both auth and `moq-webrtc`).

Two concrete startup delays in `rs/moq-webrtc`:

1. **Pinned DTLS 1.2 (`rs/moq-webrtc/src/session.rs:887-893`)**: `rtc_config()` pins `.set_dtls_version(str0m::config::DtlsVersion::Dtls12)` (introduced in [moq-dev/moq#8963](https://github.com/moq-dev/moq/pull/8963)), forcing a 2-RTT DTLS 1.2 handshake on every WHIP/WHEP session. Switch to `DtlsVersion::Auto` so DTLS 1.3-capable peers complete in 1 RTT while DTLS 1.2-only peers continue negotiating DTLS 1.2. Verify against Chromium and Firefox in the WebRTC interop/smoke tests and with a str0m loopback test asserting DTLS 1.3 negotiation.
2. **Forced 100 ms join replay (`rs/moq-webrtc/src/egress.rs:340, 350-353`)**: Egress subscribes with `Start::Live { min: Some(MAX_DELAY), max: Some(MAX_DELAY) }` (`MAX_DELAY = 100 ms`), replaying up to 100 ms of buffered media on join. Set `min: Some(Duration::ZERO)` (keeping `max: Some(MAX_DELAY)` for superseded groups; note `min: None` removes the lag limit per `rs/moq-net/src/model/subscription.rs:230-233` and would reach back to older cached GOPs) so a viewer joins at the live edge as soon as a keyframe is ready.

Public API: none. Wire: none (standard DTLS version negotiation).

## Related

- [A typed DTLS handshake timeout error](/quest/m4/webrtc-dtls-timeout.md) - touches `moq-webrtc` DTLS error handling
