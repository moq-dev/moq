# [S] Fix Rust kuic::mux and JS @moq/qmux wire, datagram, and idle-timer parity

## Goal

Align `rs/kuic/src/connection/mux/` and `js/qmux/` on the four verified protocol and state-machine divergences: RFC 9000 `STREAM_DATA_BLOCKED` stream validation in Rust, bilateral `maxDatagramFrameSize: null` datagram disable in JS (matching Rust `kuic::mux`, `rs/qmux/src/config.rs:73`, and `moq-net`/`@moq/net`'s single `max_datagram_size == 0` contract), exact fixed-point `maxDatagramSize` and post-handshake idle timer arming in JS, and ignoring `MAX_RECORD_SIZE` on `qmux-00` in JS.

Non-goals: splitting send vs receive datagram capability on `kixel-net::transport::Session` (would break the transport trait), unifying `kuic`'s QUIC and QMux timers/parameter codecs internally (owned by `/quest/0.24/qmux-consolidation/core.md`), or changing public `qmux`/`@moq/qmux` APIs.

## Plan

Steps:

1. **Rust `STREAM_DATA_BLOCKED` validation (`rs/kuic/src/connection/mux/mod.rs:911-917`)**:
   - Validate direction, peer `MAX_STREAMS` limit (`STREAM_LIMIT_ERROR`), and opened state for local bidi streams (`STREAM_STATE_ERROR`) per RFC 9000 §19.13 (matching JS `js/qmux/src/session.ts:1234` `#checkStream`), instead of checking only local uni streams.
2. **JS bilateral `maxDatagramFrameSize: null` disable (`js/qmux/src/session.ts:1267`)**:
   - Keep Rust `rs/kuic/src/connection/mux/mod.rs:1058,1078-1079` disabling datagrams in both directions when local `max_datagram_frame_size` is `None` (required because `rs/moq-net/src/lite/subscriber.rs:2762,3793`, `rs/kixel-net/src/link/mod.rs:259`, and `js/net/src/lite/subscriber.ts:1252,4092` all treat `max_datagram_size() == 0` as no datagrams in either direction).
   - Gate `js/qmux/src/session.ts:1267` on `this.#ourParams.maxDatagramFrameSize > 0n` as well as `params.maxDatagramFrameSize > 0n`, matching its own JSDoc (`session.ts:66`: *"null disables datagrams"*) and Rust `kuic::mux`.
3. **JS post-handshake idle timer (`js/qmux/src/session.ts:1085,1404`)**:
   - Defer starting `#idleLoop` until peer `QX_TRANSPORT_PARAMETERS` arrive (running only the handshake timer during the handshake), matching Rust `rs/kuic/src/connection/mux/timer.rs:105` so an `idleTimeout < handshakeTimeout` cannot prematurely abort a handshake with `"idle timeout"`.
4. **JS exact `maxDatagramSize` and `qmux-00` `MAX_RECORD_SIZE`**:
   - Fix `js/qmux/src/session.ts:1275-1277` to compute the exact fixed-point payload limit (avoiding the off-by-1 error at varint thresholds such as `cap = 65` yielding `62` instead of `63`, matching Rust `Datagram::max_payload`) and clamp safely before `Number(payload)` when a peer advertises `> Number.MAX_SAFE_INTEGER`.
   - Gate `MAX_RECORD_SIZE_ID` parsing in `js/qmux/src/frame.ts:299,541` on `usesRecords(version)` so `qmux-00` skips it as an unknown parameter, matching Rust `rs/kuic/src/connection/mux/params.rs:178`.
5. Add unit tests in `rs/kuic` and `js/qmux` for all four behaviors and run `just ci`.

Public API: none. Wire: aligns `rs/kuic::mux` and `js/qmux` with RFC 9000, QMux draft versioning, and MoQ's bilateral datagram opt-out contract.

## Related

- [Unify QMux and kuic sans-IO connection state machines](/quest/0.24/qmux-consolidation/core.md) - later internal refactor of `rs/kuic/src/connection/mux/`
