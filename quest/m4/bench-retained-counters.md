# [S] Restore the remaining retained-heap benches on swole

## Goal

The retained-heap measures [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) dropped when it moved the benches from Criterion to swole, and didn't restore itself, come back as swole benches whose `retained_bytes` (from [kixel-ai/swole#51](https://github.com/kixel-ai/swole/pull/51)) is the guard: `viewers`' heap per departed viewer, qmux `receive`'s live bytes, kio `task_capacity`'s retained bytes, and kuic `receive_bursts`' kept bytes.

Non-goals: the other measures #9854 dropped (wire and fairness tables, `size_of` lines, thread-CPU variants), and what the benches already time or count. moq-net `backing`'s retained heap after eviction and moq-uring `worker_request_reply`'s worker counters came back in #9854 (`evicted` in `rs/moq-net/benches/backing.rs`, `swole::Counter`s in `rs/moq-uring/benches/worker_turns.rs`).

## Plan

Decided 2026-11-29 (maintainer, /quest-plan from kixel-ai/swole's /quest-run): ✅ one quest for the retained-heap measures (rejected: folding into #9854, which widens an open PR; dropping it). The maintainer's newer decision of 2026-12-01 restored `backing` and the worker counters in #9854, the two its review flagged, leaving these four here.

Guidance for the implementer, to confirm against the tree:

- **Retained heap.** swole reports `retained_bytes` per call: what the second call allocated less what it freed. Shape each bench so the call leaves behind exactly what the old measure counted, and declare `items` (or `bytes`) so swole divides it per unit, as `backing`'s `evicted` does:
  - `viewers` gains a `viewer_departed` bench: setup warms each broadcast, the call joins and leaves `viewers` viewers, and `items = viewers`, so retained bytes per item is the heap a departed viewer leaves.
  - qmux `receive` reports live heap bytes per session: build the receiver rig (`Receivers::new`) and run both receive rounds inside the call, then return the rig so swole samples before it drops, since the old bench counted from before session creation and anything setup builds goes uncounted.
  - kuic `receive_bursts` reports its `kept_b`, the server's heap growth per stream from a cold connection to the end of its first burst: set up a fresh cold connection per call (a by-value input) and return what it holds, rather than measuring a warmed round, which can read zero when the first burst is what retained.
  - Keep the timed workloads both benches have today beside these.
  - kio `task_capacity` measures what the call keeps, per task as its old table did.
- Verify each restored measure moves when it should: revert the fix it guards and confirm `retained_bytes` grows, then restore it.

Public API: none. Wire: none.

## Related

- [Adopt swole's fast linker and test runner, and quest's cached polyglot checks](/quest/m4/dev-loops/adopt-swole-runner.md) - the other swole bump moq waits on
