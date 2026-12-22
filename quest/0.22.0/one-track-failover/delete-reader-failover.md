# [M] Delete per-reader failover

## Goal

`rs/moq-net/src/model/resume/{reader,copy,fold,subscriber}.rs` and the `Routed` backend that `track/` and `broadcast.rs` dispatch on are gone. `recover.rs` stays.

## Plan

- Move tests that build a `RouteRequest` directly onto a front, and delete those that only exercise the old engine.
- `Recover` drops its `Reader` and `RoutedState` side.
- Delete `resume/fetch.rs` too if the logical track's fills cover it.
- Quests that name `resume::Reader` or `resume::Subscriber`, such as the relay fast path's fallback, mean `track::Subscriber` from here on. Update them.
- Drop the Rust half of [the owed-walk quest](/quest/m4/owed-walk-skipped-in.md), whose code goes with `Reader`.

Public API: none. Wire: none.

## Required

- [Fronts feed one logical track](/quest/0.22.0/one-track-failover/switch-fronts.md) - removes the last production use
- [Prove moq-net's one-track feed with klaw and retire ResumeReader.tla](/quest/0.22.0/formal-invariants/moq-net-one-track-feed.md) - retires the model and coverage rows that name these files
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.22.0/formal-invariants/moq-net-failover-chain.md) - retires the rest of them
