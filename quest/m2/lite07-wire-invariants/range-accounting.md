# [M] Prove lite-07 per-range subscription, drop, and reset accounting or fix counterexamples

## Goal

In `rs/moq-net`, `moq-lite-07` `Priority`, `Group Order`, `Max Age`, `SUBSCRIBE_DROP`/`SKIP`, `GROUP_END`, and `RESET_STREAM_AT` accounting stays consistent across subscription updates, age expiry, and plain resets, without dropping owed groups or stranding credit. Each invariant is proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Non-goals: the other three wire-invariant families (sibling quests in this epic); the full subscription machine as a pure `kio::model` replacement for `verify/subscribe/`, which stays in [moq-net-subscribe-machine](/quest/m4/formal-invariants/moq-net-subscribe-machine.md).

## Plan

Waits on [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) per the epic's 2026-11-30 split and on [group-skip-and-drop](/quest/m2/group-skip-and-drop/README.md) (decided 2026-11-30): `#9961` changes how drops are recorded and answered, and `group-skip-and-drop` removes per-group error tombstones and splits `lite-07-wip` `SUBSCRIBE_DROP` into `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD`, so proving after both avoids proving state and wire framing about to be deleted.

Scope: `src/model/subscription/{cover,window}.rs`, `src/lite/{publisher,subscriber}.rs`, `src/tail.rs`, including `TrackRun` (`src/lite/publisher.rs`) and `SubFillRun` (`src/lite/subscriber.rs`), and the drop and skip records in `src/model/track.rs`. Follow the epic's [shared decisions and guidance](/quest/m2/lite07-wire-invariants/README.md) (tools, counterexample handling, `kio::model`/Verus setup).

Checks to state and prove:
- Every group start in an asked range settles (delivered, `SUBSCRIBE_SKIP`, `SUBSCRIBE_DROP`, `SUBSCRIBE_OLD`, or covered by a `GROUP_END`) across range updates, `Max Age` expiry, and resets, with no group delivered twice. A drop notice naming a start the receiver already accounted for is allowed after a reset, since the publisher cannot tell whether the reset hid the group header or its `GROUP_END`. The `Max Age` a `SUBSCRIBE_OLD` names is the one it was judged by.
- Resets and preemption return every byte of stream credit, and no update leaves a group owed with no stream or verdict coming.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - rewrites the drop accounting and drop forwarding this family proves
- [Replace per-group error codes with permanent skip and retryable abort](/quest/m2/group-skip-and-drop/README.md) - deletes per-group error tombstones and splits `lite-07-wip` `SUBSCRIBE_DROP` into `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD` before this family proves them

## Related

- [Prove moq-net subscribe, dedup, and session invariants with kio::model and retire Subscribe TLA+ specs](/quest/m4/formal-invariants/moq-net-subscribe-machine.md) - post-0.22 full machine and `verify/subscribe/` retirement
