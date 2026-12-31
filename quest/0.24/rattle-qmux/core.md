# [M] Build and prove rattle/qmux sans-IO core in Rattle MIR

## Goal

Create a `#![never_panics] #![total]` `rattle/qmux` crate implementing the QMux (`qmux-00`/`01`/`02`, plus forward-ready `qmux-03` hooks) sans-IO wire codec, transport parameters, stream state & credit accounting, `RESET_STREAM` / `RESET_STREAM_AT`, `STOP_SENDING`, `QX_PING` liveness/idle timers, datagram size limits, and close/drain state machine, proved in 64-bit Rattle MIR and verified in differential parity tests against `rs/kuic/src/connection/mux`.

Non-goals: cutting `rs/qmux` or `js/qmux` over yet (handled in [rs-cutover.md](/quest/0.24/rattle-qmux/rs-cutover.md) and [js-cutover.md](/quest/0.24/rattle-qmux/js-cutover.md)); breaking published `qmux-00`/`01`/`02` wire compatibility.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit & PR review): ✅ build and prove `rattle/qmux` first as an independently landable `[M]` quest ahead of both [rs-cutover.md](/quest/0.24/rattle-qmux/rs-cutover.md) and [js-cutover.md](/quest/0.24/rattle-qmux/js-cutover.md).

### Steps

1. **Implement `rattle/qmux` (`#![never_panics] #![total]`):**
   - Reuse `rattle/moq_coding` varints/bounded readers and `rattle/kio` instants.
   - Implement `qmux-00`/`01`/`02` record/frame codecs, transport-parameter validation (duplicate rejection, `max_record_size`, `max_datagram_frame_size`, `application_protocols`), bidirectional/unidirectional stream state machines, flow-control credit conservation, `RESET_STREAM` (preserving legacy `qmux-00..02` zero-`final_size` tolerance per `js/qmux/src/recv.ts:207-222` & `session.test.ts:764`, rejecting `final_size < received` with `FINAL_SIZE_ERROR` only from `qmux-03` onward), `RESET_STREAM_AT`, `STOP_SENDING`, `QX_PING` monotonic liveness/idle timers, and close-drain.
2. **Prove core invariants in 64-bit Rattle MIR (`rattle/qmux/specs/`):**
   - Frame encode/decode round-trips, wire-length `max_datagram_frame_size` enforcement (RFC 9221 §5), `FINAL_SIZE_ERROR` enforcement from `qmux-03` onward (while preserving `qmux-00..02` legacy zero-`final_size` tolerance), stream credit conservation, bounded peer-controlled queues/buffers, and no panic / termination on arbitrary peer bytes.
3. **Differential parity harness (`rattle/qmux_cases` or `rattle/parity`):**
   - Replay scripted and randomized frame/event sequences against both `rattle/qmux` and `rs/kuic/src/connection/mux`, asserting identical outgoing bytes, error codes, and stream/connection states, with the one explicit exception on `qmux-00..02` where `rattle/qmux` tolerates legacy `RESET_STREAM` `final_size < received` (matching `js/qmux/src/recv.ts:207-222` & `session.test.ts:764`) while `kuic::connection::mux` currently rejects with `FINAL_SIZE_ERROR`.
4. **Verify & upload MIR:**
   - Update `rattle/README.md` with `rattle/qmux` and its proven-vs-tested trust boundary.
   - Run `snek prove --write` + `snek upload`, then `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just check`.

Public API: none. Wire: none.

## Role

- advice - native Rattle protocol design and MIR proofs

## Related

- [Unify QMux and kuic sans-IO connection state machines](/quest/0.23.x/qmux-kuic-core.md) - Rust `kuic::mux` reference behavior
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/0.24/qmux-consolidation/verify.md) - shared conformance vectors

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
