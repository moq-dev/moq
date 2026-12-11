# [S] Give a kio Deadlines queue its own wall time

## Goal

A caller-driven harness can make a `kio::clock::Deadlines` queue whose entered `wall()` moves with the instants it is handed, and whose `origin()` is the fixed pair from that timeline (as kio promises, since `moq-net` derives timestamps from it), without a tokio runtime or an installed `Manual` clock, and `kuic::sim::Clock` uses it, dropping its per-thread leaked runtime, its shared wall, and its `tokio` dependency.

## Plan

- Found in [moq-dev/moq#11286](https://github.com/moq-dev/moq/pull/11286): kio offers a `Deadlines` queue a wall time only through a `Manual` installed on a tokio runtime, so `kuic::sim::Clock` leaks one current-thread runtime per thread and steps one shared wall per clock entry. The moq-mux and moq-uring children of this epic face the same gap.
- Add a constructor taking the queue's starting wall time (for example `Deadlines::with_wall(now, wall)`), read by `wall()` and `Clock::current()` while the queue is entered; `origin()` returns the queue's fixed starting pair.

## Waiting

- Maintainer: add a public kio constructor for a `Deadlines` queue with its own wall time?
  - Add it (Recommended) - one small additive API replaces per-crate runtime workarounds and keeps wall and origin consistent
  - Keep the per-crate `Manual` install - no new kio API, but each harness carries a leaked runtime and shared wall state
