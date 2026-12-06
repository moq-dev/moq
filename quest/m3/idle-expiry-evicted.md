# [M] Pool idle expiry evicts instead of failing Old, and cache.duration drops its max_age ceiling

## Goal

A cache pool's idle-expiry reclamation in `moq-net` (Rust and `@moq/net`) aborts reclaimed groups with `Abort::Evicted` (`StreamError::Evicted`) instead of `StreamError::Old`, so active readers on copies with an upstream or fill handler seamlessly board a flight or refetch from upstream instead of failing `Old`. In `moq-relay`, `[cache] duration` (`--cache-duration` / `MOQ_CACHE_DURATION`) governs idle cache reclamation only and no longer clamps every track's `max_age`, so relays never invent staleness verdicts: only the original publisher's `max_age` or the subscriber's own `max_age` produces `Old`.

Non-goals: changing the default 30 s idle reclamation window (`DEFAULT_EXPIRY`), changing the 2x sweep timing bound ([moq-dev/moq#10154](https://github.com/moq-dev/moq/issues/10154)), or changing how origin publishers or subscribers apply `max_age`.

Verified by Rust and JS unit tests showing an idle-expired group on a relay or archive-backed track recovers via a flight/refill instead of returning `Old`, an idle-expired group on a standalone origin track without a fill handler surfaces `Evicted` (matching byte-pressure eviction), and a `moq-relay` configured with `cache.duration` preserves tracks' advertised `max_age` and refetches idle-evicted groups from upstream.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):

- ✅ Idle expiry always aborts with `Abort::Evicted` everywhere, AND remove `[cache] duration`'s `max_age` ceiling in `moq-relay` (rejected: keeping explicit `cache.duration` clamping `max_age` as an operator staleness cap, which still lets relays invent `Old` verdicts the origin did not issue; using `Evicted` only on relay copies while keeping `Old` on origin tracks, which breaks origin archive/refill handlers that want idle RAM eviction to transparently reload from storage).

Root cause: `TrackState::expire_closed` (`rs/moq-net/src/model/track.rs:3874`) and `TrackState::evict_expired_scan` (`rs/moq-net/src/model/track.rs:3912`) abort idle groups with `Error::Stream(StreamError::Old)` instead of `Abort::Evicted` (and `rs/moq-relay/src/cache.rs:72-74,100` sets `Cache::duration` as a ceiling on every track's `max_age`). Because `GroupConsumer::shed_next` (`rs/moq-net/src/model/group.rs:5422`) only triggers flight recovery for `state.outcome.evicted()`, a 30 s idle sweep kills active readers with `Old` even when upstream still has the group.

Guidance:

- In `rs/moq-net/src/model/track.rs`, change `expire_closed` and `evict_expired_scan` to evict with `Abort::Evicted` (using the same eviction path as byte-pressure eviction so `state.outcome.evicted()` is true and readers with fill handlers board a flight or refetch).
- Mirror the change in `js/net/src/track.ts` / `js/net/src/group.ts` and update existing idle-expiry tests and doc comments in `rs/moq-net/src/model/cache.rs` (`Config::with_expiry`) that assert `StreamError::Old` for idle reclamation.
- In `rs/moq-relay/src/cache.rs` and its callers (cluster/session track-info forwarding), stop clamping track `max_age` with `Cache::duration` (remove the redundant ceiling field if unused), and update `rs/moq-relay` CLI help, `MIGRATE.md`, and `doc/` pages that describe `cache.duration` as a `max_age` ceiling. Note that [relay-psi-cache-eviction](/quest/m3/relay-psi-cache-eviction.md)'s consumer-pin and history-floor retention bound still reads `Pool::expiry()` directly and stays unaffected.
- Check whether `just test interop --all` or any relay integration tests expect `Old` from idle expiry rather than `Evicted` and update them to assert recovery / `Evicted`.

Public API: behavior change on `moq-relay`'s `[cache] duration` (`--cache-duration` / `MOQ_CACHE_DURATION`), which now governs idle cache reclamation only and no longer clamps track `max_age` (no `!` in PR title, behavior-only); `Pool` idle reclamation surfaces `StreamError::Evicted` instead of `StreamError::Old` when no fill handler recovers it. Wire: none.

## Related

- [Tiered RAM-governed live-group cache and warm-start head](/quest/m3/unbounded-groups/dynamic-tail.md) - sibling RAM-governed cache tiering work
- [Group flights in @moq/net](/quest/m3/unbounded-groups/js-flights.md) - enables JS readers to recover idle-evicted groups via flights
- [Relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) - reads `Pool::expiry()` for consumer-pin and history-floor bounds
