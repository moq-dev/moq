# [S] Fix unknown bidi control-stream STOP_SENDING code and 62-bit SETUP version decoding

## Goal

Ensure forward-compatible wire evolution across both `moq-lite` implementations (`rs/moq-net` and `@moq/net`) by:
1. Sending `StreamError::NotSupported` (`0x30`) on **both** halves (`RESET_STREAM` and `STOP_SENDING`) when `rs/moq-net` refuses an unknown or unsupported bidirectional control stream type (matching `@moq/net` and `kixel-net`), rather than leaking `STOP_SENDING(Cancel)` (`0x00`) on `Reader` drop.
2. Decoding full 62-bit QUIC varint version codes (`u62()`) in `@moq/net`'s `moql` fallback `CLIENT_SETUP` / `SERVER_SETUP` messages (`js/net/src/lite/compat.ts`) so a future peer offering a 62-bit experimental or GREASE version alongside a supported `moq-lite` version negotiates cleanly instead of crashing with a varint overflow error.

Non-goals: changing negotiated wire versions, altering `moq-lite-07`'s strict unknown-message rules inside already-established announce/subscribe/tracks streams, or changing public Rust/JS APIs.

## Plan

### Verified root causes

1. **Rust `lite` unknown bidi control stream leaks `STOP_SENDING(Cancel)`**:
   - `rs/moq-net/src/lite/publisher/control.rs:463-478`: when `Control::poll` rejects an unknown/version-gated bidi control stream type (line 468) or runs out of `discoveries` slots on pre-`lite-07` announce streams (line 477), it calls `stream.writer.abort(&Error::Stream(StreamError::NotSupported))` and returns `Poll::Ready(Ok(()))`, dropping `stream.reader` untouched.
   - `Stopping::drop` (`rs/moq-net/src/coding/reader.rs:110-126`) aborts any unstopped open `Reader` with `StreamError::Cancel` (`0x00`), so the peer's write half receives `STOP_SENDING(Cancel)` instead of `STOP_SENDING(NotSupported)` (`0x30`).
   - By contrast, `js/net/src/lite/connection.ts:610-611` aborts both halves with `StreamCode.NotSupported`, and `rs/kixel-net/src/link/service.rs:936-945` (`refuse()`) resets send and stops recv with `ResetCode::NOT_SUPPORTED`.
   - The existing regression test `unknown_control_types_reset_only_their_stream` (`rs/moq-net/src/lite/publisher/tests.rs:425-470`) only inspects `log.resets()` and never asserts the `STOP_SENDING` code.
2. **JS `moql` fallback SETUP crashes on 62-bit version codes**:
   - `js/net/src/lite/compat.ts:55` (`ClientSetup.decode`) and `js/net/src/lite/compat.ts:84` (`ServerSetup.decode`) decode version codes with `body.u53()` into `number`, whereas `rs/moq-net/src/coding/version.rs:23` decodes full 62-bit QUIC varints (`coding::Version(u64)`).
   - A peer advertising any unknown 62-bit version code (`> 2^53 - 1`, such as a GREASE value or a 62-bit experimental draft identifier) in `CLIENT_SETUP` causes `js/net/src/connection/accept.ts:140-166` to throw during decode before `select()` can skip the unknown entry and pick the shared `moq-lite` version.

### Implementation steps

1. **Abort both halves with `NotSupported` in `rs/moq-net`**:
   - Add a `pub(crate) fn abort(&mut self, err: &Error)` helper on `Stream` (`rs/moq-net/src/coding/stream.rs`) that aborts both `self.writer` and `self.reader` with `err`, and use it at `rs/moq-net/src/lite/publisher/control.rs:468` and `control.rs:477` (audit any sibling `stream.writer.abort(...)` calls in `control.rs` where `stream` is immediately dropped).
   - Extend `unknown_control_types_reset_only_their_stream` (`rs/moq-net/src/lite/publisher/tests.rs:425-470`) to record and assert `STOP_SENDING` codes equal `StreamError::NotSupported.to_code()` alongside `RESET_STREAM`.
2. **Decode 62-bit version codes in `@moq/net` `moql` fallback SETUP**:
   - Change `ClientSetup.versions` and `ServerSetup.version` in `js/net/src/lite/compat.ts:41-95` to decode with `body.u62()` and encode with `w.u62(...)` (storing `readonly bigint[]` / `bigint`, or preserving `bigint` on decode while accepting `number | bigint` on encode). `lite/compat.ts` is internal (`@moq/net` does not export `ClientSetup` or `ServerSetup`).
   - Update `js/net/src/connection/accept.ts:140-166` (`select`) and `js/net/src/connection/connect.ts:750-765` (`negotiate`) to compare `bigint` wire version codes cleanly against `Lite.Version` values (`BigInt(v)`), skipping unknown 62-bit codes cleanly.
   - Add unit tests in `js/net` covering `CLIENT_SETUP` containing a 62-bit unknown version code (e.g., `0x3fff_ffff_ffff_ffffn`) ahead of a supported `moq-lite` version, plus a `SERVER_SETUP` carrying a 62-bit unknown version producing the unsupported-version error rather than a varint overflow error.
3. **Verify**:
   - Run `just check` and `just test interop --all` (wire change across Rust and JS).

Public API: none. Wire: bug fix (corrects `STOP_SENDING` error code on refused unknown bidi control streams to `NotSupported`; accepts full 62-bit QUIC varint version codes in JS `moql` SETUP).

## Related

- [Stop Writer::drop from resetting cleanly finished streams on real transports](/quest/0.22.0/writer-finish-drop-reset.md) - sibling `rs/moq-net` stream reset/FIN hygiene fix
- [Audit interop test coverage](/quest/0.24/audit-interop.md) - recurring cross-implementation wire interop audit
