# [M] Retire ReceiveCredit.tla with kla::live

## Goal

Every safety and liveness invariant across all five `rs/moq-net/verify/credit/ReceiveCredit*.cfg` configurations (`Owed`, `Mixed`, `Segments`, `Guards`, `Wide`) runs directly on `kuic`'s receive-credit and stuck-window eviction code via `kla` / `kla::live` in `cargo nextest`, and `rs/moq-net/verify/credit/ReceiveCredit.tla` (plus `.agents/skills/verify-credit/` once [send-credit-machine](/quest/m3/send-credit-machine.md) also retires `SendCredit.tla`) is deleted.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `ReceiveCredit.tla` retirement out of monolithic `quic-and-congestion.md` into its own finite, single-tool (`kla::live`) quest.

Scope:
- Model `kuic`'s stream leases, paused-stream budget, window shrinking, and lowest-ranked stuck-window eviction directly on the Rust state machine with `kla` / `kla::live`, asserting `Books`, `WithinWindow`, and progress/no-deadlock across all five `ReceiveCredit*.cfg` scenarios with witness reachability checks.
- Delete `rs/moq-net/verify/credit/ReceiveCredit.tla` and `ReceiveCredit*.cfg` (and `.agents/skills/verify-credit/` if `SendCredit.tla` is already gone) and update Nightly `tla` matrix legs. Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m3/send-credit-machine.md) - retires `SendCredit.tla` alongside `ReceiveCredit.tla`
