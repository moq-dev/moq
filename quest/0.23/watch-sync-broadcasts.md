# [S] js/watch: re-land sibling broadcast wall-clock Timeline sync

## Goal

Re-land [moq-dev/moq#9688](https://github.com/moq-dev/moq/pull/9688) (shared `Timeline` and `<moq-sync>` aligning sibling `<moq-watch>` broadcasts through each broadcast's catalog `sync.clock`) once `version.json` opens the `breaking` phase. Non-goals: redesigning the `#9688` implementation or adding a Rust player counterpart.

## Plan

Landed 2026-12-06 as [moq-dev/moq#9688](https://github.com/moq-dev/moq/pull/9688)
(a shared `Timeline` and `<moq-sync>`) and reverted to keep the 0.22 additive
phase: it added required properties to published `@moq/watch` types,
`PlayerInput.timeline`, `SyncInput.clock` and `SyncInput.timeline`, and
`SyncOutput.timeline`, which `just api-diff --deny` reads as breaks against
0.22.0. Callers pass these records only through `Signals.Inputs`, which makes
every key optional, but the maintainer kept the JS rule strict (2026-12-07):
only class members, namespace declarations, and zod optional fields count as
additions. Re-land from `#9688`'s diff once `quest/0.23/` unparks for
`phase = "breaking"`; it is breaking, so its PR title takes `!` and its Impact says
how to migrate. Two of its fixes stayed on `main` with the revert: `Sync.fold`
reads the lookahead from its inputs, and the latency slider clamps its handle.

Public API: breaking in `@moq/watch` (`PlayerInput.timeline`, `SyncInput.clock`, `SyncInput.timeline`, `SyncOutput.timeline`). Wire: none.

## Closes

- [#9612](https://github.com/moq-dev/moq/issues/9612) - watch: play sibling broadcasts in sync through `sync.clock`

## Related

- [Data tracks in sync](/quest/parked/watch-data-sync.md) - also registers new kinds of track with `Sync`
