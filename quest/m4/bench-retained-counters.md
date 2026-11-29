# [S] Restore retained-heap benches and record worker counters on swole

## Goal

The five retained-heap measures [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) dropped when it moved the benches from Criterion to swole come back as swole benches whose `retained_bytes` (from [kixel-ai/swole#51](https://github.com/kixel-ai/swole/pull/51)) is the guard: moq-net `backing`'s retained heap after eviction, `viewers`' heap per departed viewer, qmux `receive`'s live bytes, kio `task_capacity`'s retained bytes, and moq-quic `receive_bursts`' kept bytes. moq-uring's `worker_request_reply` (`rs/moq-uring/benches/worker_turns.rs`) records its worker counters with [`swole::Counter`](https://github.com/kixel-ai/swole/pull/57) instead of printing them to stderr, where swole swallows them.

Non-goals: the other measures #9854 dropped (wire and fairness tables, `size_of` lines, thread-CPU variants), and what the benches already time or count.

## Plan

Decided 2026-11-29 (maintainer, /quest-plan from kixel-ai/swole's /quest-run): ✅ one quest for both (rejected: folding into #9854, which widens an open PR; dropping it, since `backing`'s retained-heap ratio was that bench's main guard). Both need only a swole pin past [kixel-ai/swole#57](https://github.com/kixel-ai/swole/pull/57) and touch only benches.

Placed in m4: benchmarks nobody waits on, beside the bench work #9854 leaves (which finishes the bench-harness quest), and no consumer names these measures.

Guidance for the implementer, to confirm against the tree once #9854 lands:

- **Retained heap.** swole reports `retained_bytes` per call: what the second call allocated less what it freed. Shape each bench so the call leaves behind exactly what the old measure counted, and declare `items` (or `bytes`) so swole divides it per unit:
  - `viewers` gains a `viewer_departed` bench: setup warms each broadcast, the call joins and leaves `viewers` viewers, and `items = viewers`, so retained bytes per item is the heap a departed viewer leaves.
  - `backing` restores its eviction cases: the call receives, evicts, and flushes `crossbeam_epoch` (`crossbeam_epoch::pin().flush()` until deferred frees run) before returning, so deferred frees don't read as retained.
  - qmux `receive` reports live heap bytes per session: build the receiver rig (`Receivers::new`) and run both receive rounds inside the call, then return the rig so swole samples before it drops, since the old bench counted from before session creation and anything setup builds goes uncounted.
  - moq-quic `receive_bursts` reports its `kept_b`, the server's heap growth per stream from a cold connection to the end of its first burst: set up a fresh cold connection per call (a by-value input) and return what it holds, rather than measuring a warmed round, which can read zero when the first burst is what retained.
  - Keep the timed workloads both benches have today beside these.
  - kio `task_capacity` measures what the call keeps, per task as its old table did.
- **Worker counters.** Declare `swole::Counter` statics (`TURNS`, `PASSES`, `ENTERS`, `RX_DATAGRAMS`, names in `[a-z0-9_]` up to 28 bytes) and add each delta in `request_reply::rounds`, such as `TURNS.add(after.turns - before.turns)`, deleting the `eprintln!`.
- Verify each restored measure moves when it should: revert the fix it guards (such as the 2 KiB frame copy `backing` checks) and confirm `retained_bytes` grows, then restore it.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) merged with a swole pin past [kixel-ai/swole#57](https://github.com/kixel-ai/swole/pull/57) (which follows [#51](https://github.com/kixel-ai/swole/pull/51)); check the `swole` input in `flake.lock` and swole's revision in `Cargo.lock`, and bump both together if #9854 landed an older pin

## Related

- [Nightly reruns only the benchmarks it is asked for](/quest/m3/nightly-benchmarks-input.md) - selects benches by the names these add
- [Adopt swole's fast linker and test runner, and quest's cached polyglot checks](/quest/m4/dev-loops/adopt-swole-runner.md) - the other swole bump moq waits on
