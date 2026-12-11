# [M] Close lite-07 stream and wire conformance gaps in moq-net and @moq/net

## Goal

Close the eight verified `lite-07` stream-reset, framing, Setup/GOAWAY trailing-data, active `Subscribe ID` uniqueness, path-limit/syntax, and DEFLATE reset-code conformance gaps across `moq-net`, `kixel-net`, and `@moq/net`, aligning both implementations and `draft-lcurley-moq-flate` on `WRONG_SIZE` (`0x37`).

Non-goals: adding `InvalidPrefix::TooLong` to `Prefix::from_str` (keep the 4,096-byte `AUTH_OK` cap at wire decode in `0.22.0`) or breaking valid `lite-07` peers.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11184](https://github.com/moq-dev/moq/issues/11184)):
- ✅ Enforce the `AUTH_OK` 4,096-byte prefix cap at wire decode in `0.22.0` so there is no public API change (rejected: adding `InvalidPrefix::TooLong` to `Prefix::from_str` in `0.22.x`).
- ✅ Standardize DEFLATE inflated-size mismatch on `WRONG_SIZE` (`0x37`) across Rust, JS, and `draft-lcurley-moq-flate.md:70` (rejected: `MALFORMED_TRACK` `0x12`).

Verify and fix all eight gaps across Rust (`rs/moq-net`, `rs/moq-tokio`) and JS (`js/net`):

1. **Bidi stream `0x0` on `lite-07` (`rs/moq-net/src/lite/publisher.rs:462-472,504`, `js/net/src/lite/connection.ts:527-528`)**: Reset unknown bidi stream `0x0` with `NOT_SUPPORTED` (`0x30`) on `has_setup_stream()` versions (`lite-05+`), keeping `PROTOCOL_VIOLATION` only on pre-`lite-05` where bidi `0x0` is the Session stream.
2. **Unknown uni stream types (`rs/moq-net/src/lite/subscriber.rs:1507-1547`, `js/net/src/lite/connection.ts:631`)**: Reset with `NOT_SUPPORTED` (`0x30`) instead of `INTERNAL_ERROR` (`0x0`).
3. **`moq-ietf` stream framing errors in Rust (`rs/moq-net/src/lite/subscriber.rs:1565-1571,2085,2102,2114`)**: Map `FrameIngest::poll` framing errors to `MALFORMED_TRACK` (`0x12`) instead of `SESSION_CLOSED` (`0x3`).
4. **`PROBE` stream when publisher advertised `ProbeLevel::None` (`rs/moq-net/src/lite/{session.rs,publisher.rs}`, `js/net/src/lite/publisher.ts:3348-3355`)**: Pass `our_setup.probe` into Rust's `Publisher` and reset incoming `PROBE` streams with `NOT_SUPPORTED` (`0x30`) in both Rust and JS when `ProbeLevel::None` was advertised (`draft-lcurley-moq-lite.md:243`).
5. **Setup Stream trailing bytes and second `GOAWAY` (`rs/moq-net/src/lite/{publisher.rs:514-534,subscriber.rs:1548-1554,setup.rs}`, `js/net/src/lite/connection.ts:567-574,620-629`)**: Deliver `SETUP` to `peer_setup` immediately on decode, then enforce FIN with zero trailing bytes on the Setup Stream afterward without gating `peer_setup` (including in Rust's pre-admission `SetupAccept::poll` reader so relays reject trailing bytes on the client's first Setup Stream too). Keep watching the `GOAWAY` stream after recording the first `GOAWAY` (without blocking `GOAWAY` handling on FIN, since a sender may hold the stream open until ready to close) to close with `PROTOCOL_VIOLATION` if a second `GOAWAY` or trailing bytes arrive.
6. **Active `Subscribe ID` uniqueness (`rs/moq-net/src/lite/publisher.rs`, `js/net/src/lite/publisher.ts`)**: Track active `Subscribe ID`s across open `SUBSCRIBE` and `DATAGRAMS` streams on the session and close with `PROTOCOL_VIOLATION` on a live collision (`draft-lcurley-moq-lite.md:239,765`).
7. **`AUTH_OK` 4,096 B path prefix cap & Rust `SETUP.Path` RFC 3986 validation (`rs/moq-net/src/lite/{auth.rs,setup.rs}`, `js/net/src/lite/auth.ts`, `rs/moq-tokio/src/server.rs:1547-1566`)**: Enforce `<= 4096` bytes on decoded `AUTH_OK` path prefixes in Rust and JS (`draft-lcurley-moq-lite.md:1010`), and validate `SETUP.Path` against RFC 3986 syntax in Rust while preserving the legacy relative Unix-socket `?path=room` spelling on receive (`rs/moq-relay/tests/integration/smoke.rs:834` covers released clients sending bare `room`) and having new clients emit `/room`.
8. **DEFLATE inflated-size mismatch (`js/net/src/flate/decoder.ts:25,63`, `drafts/draft-lcurley-moq-flate.md:70`)**: Change JS to reset with `StreamCode.WrongSize` (`0x37`, matching Rust `rs/moq-net/src/model/flate.rs:123,226,234`) and clarify `draft-lcurley-moq-flate.md:70` to name `WRONG_SIZE`.
- Add unit tests in Rust and JS for every item and run `just test interop --all` and `just drafts check`.

Public API: none. Wire: conforms to published `moq-lite-07` and clarifies `draft-lcurley-moq-flate`.

## Closes

- [#11184](https://github.com/moq-dev/moq/issues/11184)
