# [L] Prove implicit invariants in kuic and kongest, and retire ReceiveCredit.tla

## Goal

Every unverified implicit invariant in `rs/kuic` and `rs/kongest` (outside QMux, owned by [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md)) is systematically extracted and either proved at code level (`kla`, Verus, or Kani) or refuted with a concrete counterexample (fixed inline when small and non-breaking, or filed as a reproducible fix quest), and `rs/moq-net/verify/credit/ReceiveCredit.tla` is retired in favor of a pure `kla` check on the real receive-credit code.

Boundaries and non-goals: QMux liveness/flush/reset proofs live in [qmux-consolidation/verify](/quest/m4/qmux-consolidation/verify.md); send-credit pure machine lives in [send-credit-machine](/quest/0.22.0/send-credit-machine.md); varint/length codec proofs live in codec-kani (finished in [moq-dev/moq#10864](https://github.com/moq-dev/moq/pull/10864)); no new TLA+ models.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Pillar 2 (`kuic` + `kongest`) runs in `m4` using `kio::model`, Verus, and Kani (after codec-kani (finished in [moq-dev/moq#10864](https://github.com/moq-dev/moq/pull/10864)) lands Kani in CI), with no new TLA+ models.
- ✅ Retire `ReceiveCredit.tla` once the pure Rust `kio::model` machine matches every config in `rs/moq-net/verify/credit/ReceiveCredit*.cfg` (and delete `.agents/skills/verify-credit/` once both `ReceiveCredit.tla` and `SendCredit.tla` are retired).
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](https://github.com/moq-dev/moq/pull/10047) lands, liveness (receive credit and PTO/recovery) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Scope of implicit invariants to extract and check:
1. **Receive credit and stuck-window eviction (`ReceiveCredit.tla` replacement):** Check `kuic`'s stream leases, paused-stream budget, window shrinking, and lowest-ranked stream eviction (`Books`, `WithinWindow`, progress/no-deadlock) directly on the Rust state machine with `kla` (covering all scenarios from `ReceiveCredit*.cfg`, including `Owed`, `Mixed`, `Segments`, `Guards`, `Wide`).
2. **Stream state machines and buffers** (`rs/kuic/src/connection/{streams/,assembler.rs,send_buffer.rs}`): `RESET_STREAM_AT` + `STOP_SENDING` + `FIN` + `MAX_STREAM_DATA`/`MAX_DATA` transitions, final-size immutability, reassembly range-set bounds (`range_set/`), and no leaked/un-acked send-buffer ranges.
3. **Packet spaces, loss recovery, PTO, and CID/path lifecycles** (`sent_packets.rs`, `spaces.rs`, `paths.rs`, `cid_queue.rs`, `cid_state.rs`, `ack_frequency.rs`, `mtud.rs`, `keep_alive.rs`): packet-number monotonicity, bytes-in-flight conservation (never underflows or drifts from in-flight sent packets), PTO/loss timer arming liveness, CID rotation/retirement bounds, and path-migration state.
4. **Congestion controllers** (`rs/kongest/src/`): BBR, Cubic, NewReno, and SCReAM arithmetic and state invariants (Kani/Verus proofs that cwnd, pacing rate, RTT estimators, and loss/ECN accounting never overflow, divide by zero, or collapse below minimum bounds on arbitrary peer ACKs/timestamps).

Guidance:
- Keep fast `kla` checks in `cargo nextest` (`just check`); place Verus proofs under Nightly `just rs verify` and Kani harnesses under Nightly `just rs kani` (matching codec-kani (finished in [moq-dev/moq#10864](https://github.com/moq-dev/moq/pull/10864))).
- Assert witness reachability on each `kla` machine (under the 2026-12-12 tiered sensitivity rule) so checked invariants and liveness properties cannot pass vacuously.

Public API: none. Wire: none.

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/0.22.0/send-credit-machine.md) - retires `SendCredit.tla` alongside `ReceiveCredit.tla`
- [Prove QMux connection liveness, driver flush ordering, and Rust-to-JS wire conformance](/quest/m4/qmux-consolidation/verify.md) - covers QMux state machines via `kla`
