# [M] Retain a publisher's skip boundary past cache eviction (Rust and JS)

## Goal

A local `moq-net` / `@moq/net` publisher remembers keys it skipped even after cache expiry or pool debt sheds the skip records, so skipped keys can never be re-created via `Requests` and later reads continue to observe `Skipped` rather than `NotFound` regardless of cache state or reader count.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10300](https://github.com/moq-dev/moq/issues/10300) (imported into `m3` 2026-12-02 per maintainer rule that every open issue has a quest).

Today `TrackState::expire_drops` / `shed_drops` (`rs/moq-net/src/model/track.rs`) and `#keptDrops` / `#rearmDrops` (`js/net/src/track.ts`) drop skip records under expiry or pool pressure, allowing `create_group` (which checks only `state.skipped(info.start)`) to re-create a previously skipped key and making reader gap verdicts depend on cache state.

Steps:
- Represent a bounded publisher write/skip boundary cleanly (accounting for out-of-order creates through live `Requests` handles where keys below a created group remain owed while the handle lives) in both Rust and JS without unbounded memory growth.
- Add paused-clock tests in Rust and JS verifying that after cache shedding and idle expiry, skipped keys still refuse re-creation and report `Skipped` identically across direct and relayed readers.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - establishes publisher accounting baseline

## Related

- [Exact fill drops](/quest/m3/exact-fill-drops.md) - bounded fill-drop record retention

## Closes

- [#10300](https://github.com/moq-dev/moq/issues/10300)
