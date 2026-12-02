# [M] Retain a publisher's skip boundary past cache eviction (Rust and JS)

## Goal

A local `moq-net` / `@moq/net` publisher remembers keys it skipped even after cache expiry or pool debt sheds the skip records, so skipped keys can never be re-created via `Requests` and later reads continue to observe `Skipped` rather than `NotFound` regardless of cache state or reader count.

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Split out of [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178), tracked in [moq-dev/moq#10300](https://github.com/moq-dev/moq/issues/10300) (imported into `m3` 2026-12-02 per maintainer rule that every open issue has a quest).

Today `TrackState::expire_drops` / `shed_drops` (`rs/moq-net/src/model/track.rs`) and `#keptDrops` / `#rearmDrops` (`js/net/src/track.ts`) drop skip records under expiry or pool pressure, allowing `create_group` (which checks only `state.skipped(info.start)`) to re-create a previously skipped key and making reader gap verdicts depend on cache state.

Steps:
- Separate **write admission** from **historical gap verdicts** and specify exact behavior after payload-cache eviction for both `Requests`-backed and live-only publishers (in both Rust and JS):
  - **Write admission with a live `Requests` handle:** a `Requests` handle can create group 30, skip group 20, and still owe group 10, so a single monotonic frontier cannot both reject 20 and admit 10. Retain sparse skip decisions above the handle's lowest still-owed key (and a monotonic retired-write frontier below it) independently of payload-cache eviction while the handle lives, so payload pressure never drops active skip records guarding owed keys.
  - **Historical gap verdicts with an attached `Requests` history handler:** keep in-memory skip runs bounded by the pool/eviction budget, and once an in-memory skip run is retired, delegate reads of that span back to the `Requests` history handler (the authoritative source, such as `moq-archive`, which returns exact `Skipped` vs `NotFound` verdicts).
  - **Live-only publishers (no `Requests` history handler):** keep a compact publisher-side record distinguishing skipped runs from evicted produced groups (decoupled from payload-frame eviction and coalesced/bounded by `Publisher Max Age` or track lifetime) so evicted produced groups still report `NotFound` and skipped runs still report `Skipped` identically across direct and relayed readers. If an unbounded live-only track with no `Max Age` exceeds its metadata cap, retire the oldest span monotonically past a track-wide floor and report keys below that floor as `NotFound` consistently across both direct and relayed readers (never depending on cache state or reader count).
- Add paused-clock tests in Rust and JS covering: (a) a live `Requests` handle creating 30, skipping 20, owing 10 under payload eviction (20 still rejected, 10 still admitted), (b) a `Requests`-backed publisher delegating retired skip spans back to its handler, and (c) a live-only publisher distinguishing evicted produced groups (`NotFound`) from skipped keys (`Skipped`) after payload shedding and idle expiry identically across direct and relayed readers.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - establishes publisher accounting baseline

## Related

- [Exact fill drops](/quest/m3/exact-fill-drops.md) - bounded fill-drop record retention

## Closes

- [#10300](https://github.com/moq-dev/moq/issues/10300)
