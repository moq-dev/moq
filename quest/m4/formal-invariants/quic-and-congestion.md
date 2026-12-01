# [L] Prove implicit invariants in kuic and kongest, and retire ReceiveCredit.tla

## Goal

Every unverified implicit invariant in `rs/kuic` and `rs/kongest` (outside QMux, owned by [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md)) is systematically extracted and either proved at code level (`kio::model`, Verus, or Kani) or refuted with a concrete counterexample (fixed inline when small and non-breaking, or filed as a reproducible fix quest), and `rs/moq-net/verify/credit/ReceiveCredit.tla` is retired in favor of a pure `kio::model` check on the real receive-credit code.

Boundaries and non-goals: QMux liveness/flush/reset proofs live in [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md); send-credit pure machine lives in [send-credit-machine](/quest/m4/send-credit-machine.md); varint/length codec proofs live in [codec-kani](/quest/m4/codec-kani.md); no new TLA+ models.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Pillar 2 (`kuic` + `kongest`) runs in `m4` using `kio::model`, Verus, and Kani (after [codec-kani](/quest/m4/codec-kani.md) lands Kani in CI), with no new TLA+ models.
- ✅ Retire `ReceiveCredit.tla` once the pure Rust `kio::model` machine matches every config in `rs/moq-net/verify/credit/ReceiveCredit*.cfg` (and delete `.agents/skills/verify-credit/` once both `ReceiveCredit.tla` and `SendCredit.tla` are retired).
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Scope of implicit invariants to extract and check:
1. **Receive credit and stuck-window eviction (`ReceiveCredit.tla` replacement):** Check `kuic`'s stream leases, paused-stream budget, window shrinking, and lowest-ranked stream eviction (`Books`, `WithinWindow`, progress/no-deadlock) directly on the Rust state machine with `kio::model` (covering all scenarios from `ReceiveCredit*.cfg`, including `Owed`, `Mixed`, `Segments`, `Guards`, `Wide`).
2. **Stream state machines and buffers** (`rs/kuic/src/connection/{streams/,assembler.rs,send_buffer.rs}`): `RESET_STREAM_AT` + `STOP_SENDING` + `FIN` + `MAX_STREAM_DATA`/`MAX_DATA` transitions, final-size immutability, reassembly range-set bounds (`range_set/`), and no leaked/un-acked send-buffer ranges.
3. **Packet spaces, loss recovery, PTO, and CID/path lifecycles** (`sent_packets.rs`, `spaces.rs`, `paths.rs`, `cid_queue.rs`, `cid_state.rs`, `ack_frequency.rs`, `mtud.rs`, `keep_alive.rs`): packet-number monotonicity, bytes-in-flight conservation (never underflows or drifts from in-flight sent packets), PTO/loss timer arming liveness, CID rotation/retirement bounds, and path-migration state.
4. **Congestion controllers** (`rs/kongest/src/`): BBR, Cubic, NewReno, and SCReAM arithmetic and state invariants (Kani/Verus proofs that cwnd, pacing rate, RTT estimators, and loss/ECN accounting never overflow, divide by zero, or collapse below minimum bounds on arbitrary peer ACKs/timestamps).

Guidance:
- Keep fast `kio::model` checks in `cargo nextest` (`just check`); place Verus proofs under Nightly `just rs verify` and Kani harnesses under Nightly `just rs kani` (matching [codec-kani](/quest/m4/codec-kani.md)).

Liveness (receive-credit and PTO/recovery) is checked with `kla::live`, the fairness-based checker in kixel-ai/rust2's `kla` crate, moq's model checker moved out of `kio::model`. How moq takes `kla` is an open decision under [formal-invariants](/quest/m4/formal-invariants/README.md)'s `## Waiting`.

Public API: none. Wire: none.

## Required

- [Kani proves the varint codecs and length arithmetic for every input](/quest/m4/codec-kani.md) - installs Kani and `just rs kani` in Nightly for congestion/arithmetic proofs

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m4/send-credit-machine.md) - retires `SendCredit.tla` alongside `ReceiveCredit.tla`
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/m4/qmux-consolidation/verify.md) - covers QMux state machines via `kio::model`
