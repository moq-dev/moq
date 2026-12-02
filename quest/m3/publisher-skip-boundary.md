# [M] Retain a publisher's skip boundary past cache eviction (Rust and JS)

## Goal

A local `moq-net` / `@moq/net` publisher remembers keys it skipped even after cache expiry or pool debt sheds the skip records, so skipped keys can never be re-created via `Requests` and later reads continue to observe `Skipped` rather than `NotFound` regardless of cache state or reader count.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10300](https://github.com/moq-dev/moq/issues/10300) (imported into `m3` 2026-12-02 per maintainer rule that every open issue has a quest).

Today `TrackState::expire_drops` / `shed_drops` (`rs/moq-net/src/model/track.rs`) and `#keptDrops` / `#rearmDrops` (`js/net/src/track.ts`) drop skip records under expiry or pool pressure, allowing `create_group` (which checks only `state.skipped(info.start)`) to re-create a previously skipped key and making reader gap verdicts depend on cache state.

Steps:
- Separate the **write-retirement boundary** (preventing `create_group` / `Requests` from ever re-creating keys the publisher already retired or skipped without retaining arbitrary disjoint ranges) from **historical gap verdicts** (`Skipped` vs `NotFound`).
- Because `Requests::skip_groups` accepts arbitrary disjoint ranges (and archive replay uses them on tracks with no max age), define bounded memory ownership explicitly: keep in-memory skip runs bounded by the pool/eviction budget, and specify the authoritative verdict source once an in-memory skip run is retired (for example, delegating retired historical spans back to the publisher's `Requests` history handler when one is attached so storage/archive answers exact verdicts, while a live-only publisher without a history handler retires keys monotonically below its write boundary). Mirror the design in both Rust and JS.
- Add paused-clock tests in Rust and JS covering both a live-only publisher and a `Requests`-backed publisher with disjoint `skip_groups` runs, verifying bounded memory under cache shedding and idle expiry while keeping re-creation rejected and direct vs relayed verdicts identical.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - establishes publisher accounting baseline

## Related

- [Exact fill drops](/quest/m3/exact-fill-drops.md) - bounded fill-drop record retention

## Closes

- [#10300](https://github.com/moq-dev/moq/issues/10300)
