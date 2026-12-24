# [S] Spike shared frame storage for finished JS groups

## Goal

Measure whether a reader of a complete, retained `@moq/net` group can
start at an independent cursor without replaying every frame reference
into its own queue. Report a go or stop recommendation and discard the
prototype. No public API, wire or production change.

## Plan

In `js/net/src/group.ts`, `Producer.mirror()` calls `appendFrame` once per
buffered frame even after clean FIN. Payload bytes already share storage.
[The audit](https://github.com/moq-dev/moq/pull/11879) counted 32,768
`Queue.push` calls while creating 32 consumers of one finished 1,024-frame
group, before the first read. [Lazy cache replay](https://github.com/moq-dev/moq/pull/13497)
skips unwanted groups. Here every reader asks for this group.

Use the Rust `group::Consumer` cursor over a shared frame log as a reference
(`rs/moq-net/src/model/group.rs`). Try one immutable frame sequence per
complete, plain group with a private read position per late consumer.
Leave open groups, compressed groups,
shed heads and partial copies on their current path. Preserve independent
close and expiry, and detach cursors on eviction so a slow reader cannot
pin reclaimed payloads. Verify eviction with unread frames both with
and without a recovery flight.

Extend the `js/net/bench/replay.ts` harness locally. Sweep 1, 64 and 1,024
whole frames by 1, 8 and 32 late readers. Count queue inserts during
`consume()`, check each reader drains the exact payloads in order, and
measure join latency, full drain time and retained heap after eviction
against the same Bun build. Reject a saving that just shifts the copy to
first read or extends payload lifetime. Attach the rerunnable experiment.

## Waiting

- Maintainer: Joining a finished 1,024-frame group with 32 JS readers queues 32,768 references even though all readers share the payloads. Is a shared sequence worth measuring?
  - Try read cursors on finished groups (Recommended) - Isolate replay cost without changing live delivery or recovery.
  - Keep per-reader queues - Retain one implementation for open and finished groups and its per-frame join cost.
