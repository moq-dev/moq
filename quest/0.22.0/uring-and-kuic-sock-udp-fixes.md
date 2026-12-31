# [S] Fix moq-uring handshake errors, single-segment GSO, port-0 drops, kuic-sock panics, and qmux parity

## Goal

Fix the verified transport bugs in `rs/moq-uring`, `rs/kuic-sock`, `rs/qmux`, and `js/qmux` ahead of `0.23.0`:

1. **`moq-uring` handshake timeout & socket/worker death misclassified as `Error::App { code: 0 }` (`rs/moq-uring/src/quic/driver/connection.rs:241-247, 513-544`, `driver/mod.rs:60-78`, `quic/mod.rs:110-125`):**
   - Check `expired` in `establish()` to return `Err(Error::TimedOut)` instead of `Error::App { code: 0 }`.
   - In `Connecting::establish()`, consult `self.0.shared.lost()` and the deadline before mapping `kuic::connection::Error::LocallyClosed`, and map `LocallyClosed` to `Error::Closed` (matching `moq-tokio`'s `CloseKind::Closed`) instead of `Error::App { code: 0 }`.
2. **`moq-uring` attaches `UDP_SEGMENT` (GSO) cmsg to single-segment datagrams (`rs/moq-uring/src/udp.rs:1236, 1272-1284`):**
   - Gate `SendOne::segment` on `sock.gso.get() && segments > 1` (matching `kuic-sock`'s `effective_segment_size()`) so strict Linux NIC drivers never permanently disable socket GSO on the first single-packet send and failed single sends never double-emit via `resend_unsegmented`.
3. **`moq-uring` does not drop UDP source port 0 (`rs/moq-uring/src/udp.rs:1735-1818, 2082-2108`):**
   - Drop incoming datagrams with `from.port() == 0` in both `on_recv_multi` and `on_recv_oneshot` (matching `kuic-sock/src/udp/{unix,windows}.rs`), preventing spoofed port-0 Initial DoS amplification.
4. **`kuic-sock` Unix release panics (`rs/kuic-sock/src/udp/mod.rs:190-195`, `unix.rs:372-391, 444-495, 547`):**
   - Validate `segment_size` (`0` or `> u16::MAX` returns `Err(InvalidInput)` instead of truncating to `0` and panicking in `chunks(0)`).
   - Bound `recvmmsg` by `bufs.len().min(meta.len()).min(BATCH_SIZE)` and return `Ok(0)` cleanly when `bufs` or `meta` is empty in `recv_single`/`recv_via_recvmmsg`.
5. **Minor `qmux` & `moq-crypto` fixes:**
   - `js/qmux/src/session.ts:1141-1148`: validate `max_datagram_frame_size` against the actual encoded wire frame length (matching `rs/kuic/src/connection/mux/mod.rs:914-920` and RFC 9221 §5).
   - `rs/qmux/src/transport/websocket.rs:162-169`: allow `set_ping_interval(None)` to clear a previously configured `qmux-00` WebSocket ping interval.
   - `rs/moq-crypto/src/tls/watch.rs:32, 73`: recover poisoned mutexes (`.unwrap_or_else(PoisonError::into_inner)`) instead of `.lock().unwrap()`.

Non-goals: rejecting legacy `RESET_STREAM` `finalSize < received` on published `qmux-00`/`01`/`02` (`js/qmux/src/recv.ts:207-222` and `session.test.ts:764` intentionally tolerate legacy zero `final_size` until `qmux-03`, per `AGENTS.md`'s published wire compatibility rule); consolidating `kuic-sock` and `moq-uring` Linux UDP cmsg/GSO code (tracked in [kuic-sock-uring-shared-udp.md](/quest/0.23.x/kuic-sock-uring-shared-udp.md)); consolidating `moq-tokio`/`moq-uring` drivers (tracked in [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md)); porting `js/qmux` to Rattle (tracked in [rattle-qmux](/quest/0.24/rattle-qmux/README.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified transport bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`rs/moq-uring`:**
   - Fix `establish()` and `Connecting::establish()` error classification (`Error::TimedOut`, `Error::Io` from `shared.lost()`, and `Error::Closed` for `LocallyClosed`) and add deterministic tests asserting `CloseKind` and `session_error() == None` on handshake timeout and socket death.
   - Gate `SendOne::segment` on `segments > 1` (and validate `segment <= u16::MAX as usize`), and drop `from.port() == 0` datagrams before dispatching to QUIC; add unit tests covering single-segment sends (no `UDP_SEGMENT` cmsg) and port-0 drops.
2. **`rs/kuic-sock`:**
   - Reject `segment_size == Some(0)` or `segment_size > Some(u16::MAX as usize)` with `io::ErrorKind::InvalidInput` (matching Windows), clamp `recvmmsg` to `bufs.len().min(meta.len()).min(BATCH_SIZE)`, guard empty slices in `recv_single`, and add unit tests.
3. **`rs/qmux`, `js/qmux`, and `rs/moq-crypto`:**
   - Fix `js/qmux` datagram wire-length validation (preserving `recv.ts:207-222`'s `qmux-00..02` zero-`final_size` tolerance), fix `rs/qmux` `set_ping_interval(None)` clearing on `qmux-00`, make `moq-crypto/src/tls/watch.rs` poison-resilient, and add unit tests for each.
4. **Verify:** Run `just rs fast kuic-sock`, `just rs fast moq-uring`, `just rs fast qmux`, `just rs fast moq-crypto`, `just js fast qmux`, and `just check`.

Public API: none. Wire: none (RFC/spec conformance fixes only).

## Related

- [Share Linux UDP cmsg, GSO, and port-0 filtering between kuic-sock and moq-uring](/quest/0.23.x/kuic-sock-uring-shared-udp.md) - eliminates the duplication behind bugs #2-#4
- [Consolidate QMux onto a single-source Rattle core](/quest/0.24/rattle-qmux/README.md) - eliminates Rust/JS QMux drift
