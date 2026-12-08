# [M] Prove moq-archive crash and object-store fault consistency with kla

## Goal

`moq-archive`'s producer and consumer storage protocol (`rs/moq-archive/src/{producer,consumer,layout,mock}.rs`) is exhaustively model-checked with `kla` and `kla::live` in `cargo nextest`, proving that recorder crashes between any two object writes (groups, track ends, broadcast completion markers), concurrent retention pruning, stale `LIST` vs `GET`, and 403/404/500/429 read failures never cause a consumer to invent content, misclassify a pruned group as never written, lose a committed track end, or permanently wedge live or historical reads once faults clear.

Non-goals: adding standalone `.tla` specs, changing the stored archive wire layout (`archive-write-v3`), or duplicating real-bucket provisioning (`invariants-test-archive.md`).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on verification and coverage gaps):

- ✅ Carve out `moq-archive` crash and object-store fault consistency into `0.22.x-later` now rather than waiting for `formal-invariants`' closing review, driven by real production bugs such as [moq-dev/moq#11005](https://github.com/moq-dev/moq/pull/11005) (rejected: gating `moq-archive` behind `formal-invariants`' closing review).

Implementation guidance:

- Build a deterministic fault-injecting `Store` state machine in `rs/moq-archive` driven by `kla` (and `kla::live` for progress once faults cease) over the real producer/consumer logic in `rs/moq-archive/src/{producer,consumer,layout}.rs`:
  - Model crash/restart boundaries between individual group object writes, `.info`/track-end writes, and the broadcast completion marker, including partial uploads and concurrent retention pruning.
  - Model object-store anomalies: transient `500`/`429` errors, `403` vs `404` on missing/pruned keys, and stale `LIST` snapshots lagging behind `PUT`/`DELETE`.
- Check core storage invariants:
  - `NoInventedContent`: a consumer never yields bytes, skips, or ends the producer did not commit.
  - `PrunedVsSkippedHonest`: a group removed by retention or obscured by a 403/read failure is confirmed via `LIST` and never misclassified as never published (include a negative-control mutant reproducing [moq-dev/moq#11005](https://github.com/moq-dev/moq/pull/11005) proving the model catches it).
  - `CommittedEndPreserved`: a crash or prune after a track end or broadcast finish marker never drops that end or causes a reader to hang forever (`kla::live`).
- Fix small non-breaking root causes inline if counterexamples surface; file reproducible fix quests for larger ones. Keep the `kla` suite fast enough for `cargo nextest` in `just ci`.

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - sibling `kla` invariant proofs for the core protocol pillars
- [Provision sealed test archive and read-only credential for invariants audit](/quest/0.22.x-later/invariants-test-archive.md) - real-bucket audit sampling complementing this exhaustive model
- [Archive hole verdicts](/quest/m3/archive-hole-verdicts.md) - live vs historical hole-verdict parity
- [Archive finish pruned newest](/quest/m3/archive-finish-pruned-newest.md) - finish handling when the newest group was pruned
- [Archive producer finish](/quest/0.22.x/archive-producer-finish.md) - producer finish and `.info` refresh
