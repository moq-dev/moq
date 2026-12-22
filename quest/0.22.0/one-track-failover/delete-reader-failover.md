# [M] Delete per-reader failover

## Goal

`rs/moq-net/src/model/resume/{reader,copy,fold,subscriber}.rs` and the `Routed` backend that `track/` and `broadcast.rs` dispatch on are gone. `recover.rs` stays.

## Plan

- Move tests that build a `RouteRequest` directly onto a front, and delete those that only exercise the old engine.
- Delete `resume/fetch.rs` too if the logical track's fills cover it.
- Drop the Rust half of [the owed-walk quest](/quest/m4/owed-walk-skipped-in.md), whose code goes with `Reader`.

Public API: none. Wire: none.

## Required

- [Fronts feed one logical track](/quest/0.22.0/one-track-failover/switch-fronts.md) - removes the last production use
