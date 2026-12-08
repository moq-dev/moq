# [M] Retire ReceiveCredit.tla with kla::live

## Goal

Every safety, guard, and liveness check across all eight `rs/moq-net/verify/credit/ReceiveCredit*.cfg` configurations (`ReceiveCredit.cfg`, `ReceiveCreditMixed.cfg`, `ReceiveCreditSegments.cfg`, `ReceiveCreditWide.cfg`, `ReceiveCreditThree.cfg`, `ReceiveCreditReopen.cfg`, `ReceiveCreditGuards.cfg`, and `ReceiveCreditMixedGuards.cfg`) runs directly on both `kuic`'s receive-credit/eviction code and `moq-net`'s ingest pacing and paused-budget code via `kla` / `kla::live` in `cargo nextest`, and `rs/moq-net/verify/credit/ReceiveCredit.tla` plus all eight `ReceiveCredit*.cfg` files (and `.agents/skills/verify-credit/` once [send-credit-machine](/quest/m3/send-credit-machine.md) also retires `SendCredit.tla`) are deleted.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `ReceiveCredit.tla` retirement out of monolithic `quic-and-congestion.md` into its own finite, single-tool (`kla::live`) quest.

Scope:
- Cover every row of `.agents/skills/verify-credit/SKILL.md`'s receive-credit Coverage table across **both** `kuic` (`rs/kuic/src/connection/streams/{state,recv,lease}.rs`) and `moq-net` ingest pacing and paused budgets (`rs/moq-net/src/coding/reader.rs`, `transport/boxed.rs`, `model/{pace,frame,group,track/admits,track,resume}.rs`) via `kla` / `kla::live`.
- Match the exact properties of all eight `ReceiveCredit*.cfg` configurations before deleting anything:
  - `ReceiveCredit.cfg`, `ReceiveCreditSegments.cfg`, `ReceiveCreditThree.cfg`, `ReceiveCreditWide.cfg`: `Books`, `WithinWindow`, `PausedWithinCap`, `Ends`, `EveryPauseFits`, `ChargedAllowance`, and `Progress`.
  - `ReceiveCreditMixed.cfg` (shrinking window): `Books`, `WithinWindow`, `PausedWithinCap`, `Ends`, and `Progress`.
  - `ReceiveCreditReopen.cfg` (reopening a gate): `Books`, `WithinWindow`, `PausedWithinCap`, and `Ends` (deliberately omitting `EveryPauseFits`, `ChargedAllowance`, and `Progress`, matching `ReceiveCreditReopen.cfg`).
  - `ReceiveCreditGuards.cfg` and `ReceiveCreditMixedGuards.cfg`: `Guarded` plus witness reachability checks.
- Delete `rs/moq-net/verify/credit/ReceiveCredit.tla` and all eight `ReceiveCredit*.cfg` files (and `.agents/skills/verify-credit/` if `SendCredit.tla` is already gone) and update Nightly `tla` matrix legs. Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m3/send-credit-machine.md) - retires `SendCredit.tla` alongside `ReceiveCredit.tla`
