# [L] moq-net's send credit is a pure state machine checked in cargo test

## Goal

moq-net's send credit (`rs/moq-net/src/transport/open.rs` and its cursor)
becomes a pure `StateMachine` that the I/O code drives. Its `cargo test` runs
kio's exhaustive BFS and liveness checker over the machine, checks `SendCredit.tla`'s
invariants and `PROPERTIES`, asserts TLC's distinct-state count on all five configs in
`rs/moq-net/verify/credit/` (`SendCredit`, `SendCreditPriority`,
`SendCreditStreams`, `SendCreditLive`, `SendCreditMixed`), and retires `SendCredit.tla`
so the code is its own model.

## Plan

Decided 2026-11-27 (maintainer, /quest-plan on kio's follow-ups). Milestone m4:
verification tooling nobody waits on.

- ✅ Port it (rejected: drop it, which would also drop kio's model-check
  quest). [kixel-ai/kio#26](https://github.com/kixel-ai/kio/pull/26) showed
  kio's [`lab/pure-machine`](https://github.com/kixel-ai/kio/tree/ce495aa3581085836b7aaf7e955c22d1b0f8c859/lab/pure-machine) SendCredit machine (left in
  the archived kio repository; start the port from it) reaches exactly TLC's state
  counts, 250 to 2,900 times faster than single-worker TLC.
- ✅ Keep `SendCredit.tla` as the design doc and run TLC only when the spec
  changes (rejected: retire TLC and delete the spec once the Rust machine
  matches). Superseded 2026-11-28 (maintainer, `/quest-plan` on finding and
  proving implicit invariants): ✅ retire and delete `SendCredit.tla` (and its
  `SendCredit*.cfg` configs) once the pure Rust `kla` machine matches
  its coverage and distinct-state counts, as part of retiring all Rust `.tla`
  specs under `rs/moq-net/verify/` (rejected: keeping `.tla` specs alongside
  `kla`). Delete `.agents/skills/verify-credit/` once both
  `SendCredit.tla` and `ReceiveCredit.tla`
  ([quic-and-congestion](/quest/m4/formal-invariants/quic-and-congestion.md))
  are retired.
- ✅ The checker comes from kio's `model` feature (`rs/kio/src/model.rs`), a
  dev-dependency (rejected: a copy in moq-net, which every later consumer
  would copy again). Superseded 2026-11-30 (maintainer): ✅ the checker is
  `kla`, its own crate in kixel-ai/rust2
  ([kixel-ai/rust2#1141](https://github.com/kixel-ai/rust2/pull/1141)), a
  workspace git dev-dependency pinned to a commit (rejected: kio's `model`
  feature, an optional module of an unrelated crate; its own crate in moq).

Guidance from kio#26's report:

- The machine holds only `Clone + Eq + Hash` state; waiters, `Weak` listings,
  and the data plane stay in the driver, which applies the machine's effects
  in order under the lock. The checker cannot see that boundary, so write its
  contracts down and test the driver against them.
- The spike's driver cost +266 instructions per event (+87%). Measure the
  port with the session benches; the cost is per credit event, not per frame.

Public API: none. Wire: none.

## Waiting

- kixel-ai/rust2: [kla checks liveness under fairness](https://github.com/kixel-ai/rust2/blob/main/quest/m2/kla-liveness.md) - needed to check `SendCredit.tla`'s `WF_vars(System)` and `PROPERTIES` across all five `SendCredit*.cfg` configs before retiring `SendCredit.tla`
