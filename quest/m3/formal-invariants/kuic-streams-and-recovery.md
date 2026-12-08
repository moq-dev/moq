# [M] Prove kuic stream-buffer, range-set, and loss-recovery invariants

## Goal

Named state and conservation invariants in `rs/kuic` are checked with Kani (stream state transitions and `range_set`/reassembly bounds under Nightly `just rs kani`) and `kla::live` (`sent_packets` bytes-in-flight conservation and PTO timer liveness in `cargo nextest`), fixing small non-breaking counterexamples inline.

Non-goals: receive credit (`retire-receive-credit-tla.md`), QMux (`qmux-consolidation/verify.md`), or `kongest` arithmetic (`kongest-arithmetic-kani.md`).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `kuic` stream/recovery proofs out of monolithic `quic-and-congestion.md` with explicit named properties instead of an unbounded audit.

Scope:
- **Kani (`just rs kani`) on `rs/kuic/src/range_set/` and `rs/kuic/src/connection/streams/` + `assembler.rs` / `send_buffer.rs`:**
  - `RangeSet` stays sorted, disjoint, non-empty, and preserves byte-length accounting across insert/remove/pop.
  - Final-size immutability across `FIN`, `RESET_STREAM_AT`, `STOP_SENDING`, and `MAX_STREAM_DATA`, and no leaked un-acked ranges in `send_buffer`.
- **`kla::live` (`cargo nextest`) on `rs/kuic/src/connection/sent_packets.rs` and `spaces.rs`:**
  - Packet-number monotonicity, bytes-in-flight exact conservation (equals sum of in-flight sent packets; never underflows or drifts), and PTO/loss timer arming liveness while ack-eliciting packets are in flight.

Public API: none. Wire: none.
