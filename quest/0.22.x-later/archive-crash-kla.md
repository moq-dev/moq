# [M] Prove moq-archive crash and object-store fault consistency with kla

## Goal

Extract `moq-archive`'s crash, pruning, index reconciliation, and read-verdict transitions (`rs/moq-archive/src/producer/`, `rs/moq-archive/src/consumer/` including `consumer/index.rs`, and `layout.rs`) into a pure state machine exhaustively checked with `kla` and `kla::live` in `cargo nextest`, paired with async fault-injection regression tests extending `rs/moq-archive/src/mock.rs`. Prove that crashes between object writes (groups, track `end`, broadcast `.end`), concurrent retention pruning, stale `LIST` vs `GET`, and 403/404/500/429 read failures never invent content, never drop an indexed object on a failed `GET` alone, preserve durable track ends across crashes until `.end` is committed and visible, and settle once faults clear.

Non-goals: adding standalone `.tla` specs, driving async Tokio `object_store` code directly inside `kla`, duplicating `rs/moq-archive/src/mock.rs`, changing the stored archive wire layout (`archive-write-v3`), or duplicating real-bucket provisioning (`invariants-test-archive.md`).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Carve out `moq-archive` crash and object-store fault consistency into `0.22.x-later` now rather than waiting for `formal-invariants`' closing review, driven by real production bugs such as [moq-dev/moq#11005](https://github.com/moq-dev/moq/pull/11005) (rejected: gating `moq-archive` behind `formal-invariants`' closing review).

Implementation guidance:

- Extract the pure state transitions behind `rs/moq-archive/src/producer/` and `rs/moq-archive/src/consumer/` (`consumer/index.rs`'s `Index::add`, `Index::reconcile`, `pruned`, and track/broadcast end loading) into a pure `kla` + `kla::live` state machine checked in `cargo nextest`:
  - Model crash/restart boundaries between individual group object writes, `.info`/track `end` writes, and the broadcast `.end` completion marker, including partial uploads and concurrent retention pruning.
  - Model object-store anomalies: transient `500`/`429` errors, `403` vs `404` on missing/pruned keys, and stale `LIST` snapshots lagging behind `PUT`/`DELETE`.
- Check core storage invariants matching observable archive semantics:
  - `NoInventedContent`: a consumer never yields bytes, skips, or ends the producer did not commit.
  - `PrunedConfirmedByList`: a failed `GET` alone leaves a previously indexed object present in `Index`; only a confirming `LIST` that excludes the key drops it (include a negative-control mutant reproducing [moq-dev/moq#11005](https://github.com/moq-dev/moq/pull/11005) proving the model catches it). History pruned before a fresh reader ever opens the archive is indistinguishable from never-written keys and follows the existing v2 hole compatibility rules (`archive-hole-verdicts.md`).
  - `CommittedEndPreserved`: if the recorder crashes after writing a track's `end` but before writing the broadcast's `.end`, the durable track `end` survives the crash while replay waits; once `.end` is eventually committed and visible (and faults clear), replay loads the track `end` and settles cleanly (`kla::live`).
- Reuse and extend `rs/moq-archive/src/mock.rs` (which already supports `fail_puts`, `fail_gets`, `stall_gets`, `fail_deletes`, `fail_lists`, `unordered`, `holds`, and `deny_missing`) for async producer/consumer regression tests exercising the same crash and fault scenarios end to end.
- Fix small non-breaking root causes inline if counterexamples surface; file reproducible fix quests for larger ones. Keep the `kla` suite fast enough for `cargo nextest` in `just ci`.

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - sibling `kla` invariant proofs for the core protocol pillars
- [Provision sealed test archive and read-only credential for invariants audit](/quest/0.22.x-later/invariants-test-archive.md) - real-bucket audit sampling complementing this exhaustive model
- [Archive hole verdicts](/quest/m3/archive-hole-verdicts.md) - live vs historical hole-verdict parity
- [Archive finish pruned newest](/quest/m3/archive-finish-pruned-newest.md) - finish handling when the newest group was pruned
- [Archive producer finish](/quest/0.22.x/archive-producer-finish.md) - producer finish and `.info` refresh
