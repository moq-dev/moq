# [M] Pool idle expiry evicts instead of failing Old, and cache.duration drops its max_age ceiling

## Goal

A cache pool's idle-expiry reclamation in `moq-net` (Rust and `@moq/net`) aborts reclaimed groups with `Abort::Evicted` (`StreamError::Evicted` in Rust, `Evicted` in JS) instead of `StreamError::Old` (Rust) or `TooFarBehind` (JS), so active readers on copies with an upstream or fill handler can board a flight or refetch from upstream instead of failing `Old` or `TooFarBehind`. In `moq-relay` and `moq-net`, `[cache] duration` (`--cache-duration` / `MOQ_CACHE_DURATION`) governs idle cache reclamation only and no longer clamps track `max_age`, so relays never invent staleness verdicts: only the original publisher's `max_age` or the subscriber's own `max_age` produces `Old`. The unused public `cache_duration` / `Cache::duration` fields are deprecated here so this lands during `phase = "additive"` and removed in [cache-duration-remove](/quest/0.23.0/cache-duration-remove.md).

Non-goals: changing the default 30 s idle reclamation window (`DEFAULT_EXPIRY`), changing the 2x sweep timing bound ([moq-dev/moq#10154](https://github.com/moq-dev/moq/issues/10154)), implementing JS flights themselves (owned by [js-flights](/quest/m3/unbounded-groups/js-flights.md)), or changing how origin publishers or subscribers apply `max_age`.

Verified by Rust unit tests showing an idle-expired group on a relay or archive-backed track recovers via a flight/refill instead of returning `Old`, Rust and JS unit tests showing an idle-expired group without a flight handler surfaces `Evicted` (and in JS remains in the `EVICTED` WeakSet rather than failing `TooFarBehind`), and a `moq-relay` test showing a relay configured with `cache.duration` preserves tracks' advertised `max_age` and refetches idle-evicted groups from upstream. (JS flight recovery on idle eviction is verified once [js-flights](/quest/m3/unbounded-groups/js-flights.md) lands.)

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan`):

- ✅ Idle expiry always aborts with `Abort::Evicted` (`Evicted`) everywhere, AND remove `[cache] duration`'s `max_age` ceiling in `moq-relay` (and stop applying `origin::Config::cache_duration` / `broadcast::Info::cache_duration` in `moq-net`, since `rs/moq-relay/src/cluster.rs:1709` is its only non-test caller) (rejected: keeping explicit `cache.duration` clamping `max_age` as an operator staleness cap, which still lets relays invent `Old` verdicts the origin did not issue; using `Evicted` only on relay copies while keeping `Old` on origin tracks, which breaks origin archive/refill handlers that want idle RAM eviction to transparently reload from storage).
- Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ keep this quest patch-safe during `phase = "additive"` by deprecating `moq_relay::cache::Cache::duration`, `moq_net::origin::Config::cache_duration`, and `moq_net::broadcast::Info::cache_duration` here and moving their breaking removal into [cache-duration-remove](/quest/0.23.0/cache-duration-remove.md) (rejected: holding the live eviction fix until `0.23.0`).

Root causes:
- Rust: `TrackState::expire_closed` (`rs/moq-net/src/model/track.rs:3874`) and `TrackState::evict_expired_scan` (`rs/moq-net/src/model/track.rs:3912`) abort idle groups with `Error::Stream(StreamError::Old)` instead of `Abort::Evicted`, and `rs/moq-relay/src/cluster.rs:1709` wires `cache.duration` into `origin_config.cache_duration`, which clamps every track's `max_age` (`rs/moq-net/src/model/track.rs:3043-3068`). Because `GroupConsumer::shed_next` (`rs/moq-net/src/model/group.rs:5422`) only triggers flight recovery for `state.outcome.evicted()`, a 30 s idle sweep kills active readers with `Old` even when upstream still has the group.
- JS: `#evict` in `js/net/src/track.ts:2797-2815` aborts unfinished idle-reclaimed groups with `new TooFarBehind()` (added to the `EVICTED` WeakSet, asserted in `js/net/src/cache.test.ts:84`) and leaves finished ones with their clean close. `Group.Consumer` records `TooFarBehind` as a terminal error instead of an evictable miss.

Guidance:

- In `rs/moq-net/src/model/track.rs`, change `expire_closed` and `evict_expired_scan` to evict with `Abort::Evicted` (using the same eviction path as byte-pressure eviction so `state.outcome.evicted()` is true and readers with fill handlers board a flight or refetch). Update idle-expiry tests and doc comments in `rs/moq-net/src/model/cache.rs` (`Config::with_expiry`) that assert `StreamError::Old` for idle reclamation.
- In `js/net/src/track.ts:2797-2815`, switch `#evict`'s abort error from `TooFarBehind` to `Evicted` while keeping it registered in the `EVICTED` WeakSet so the `onGroupAbort` filter (`js/net/src/track.ts:3045`) keeps working and `Group.Consumer` routes `Evicted` through flight recovery once [js-flights](/quest/m3/unbounded-groups/js-flights.md) lands; update `js/net/src/cache.test.ts:84`.
- Stop wiring `cache.duration` into `origin_config.cache_duration` at `rs/moq-relay/src/cluster.rs:1709`, remove the internal `max_age_bound`/`stale_naming_bound`/`demand_bound` ceiling helpers (`rs/moq-net/src/model/track.rs:3043-3068`), and mark `moq_relay::cache::Cache::duration` (`rs/moq-relay/src/cache.rs:100`), `origin::Config::cache_duration` (`rs/moq-net/src/model/origin.rs:131`), and `broadcast::Info::cache_duration` (`rs/moq-net/src/model/broadcast.rs:45`) `#[deprecated]` (deletion is tracked in [cache-duration-remove](/quest/0.23.0/cache-duration-remove.md)). Update the ceiling tests (`rs/moq-relay/src/cache.rs:233-238`, `271-281`, `rs/moq-relay/src/cluster.rs:4053`, `rs/moq-tokio/tests/integration/max_age.rs`, `rs/moq-net/tests/integration/open_group_past_ceiling.rs`), `rs/moq-relay` CLI help, and `doc/` pages. Note that [relay-psi-cache-eviction](/quest/m3/relay-psi-cache-eviction.md)'s consumer-pin and history-floor retention bound still reads `Pool::expiry()` directly and stays unaffected.
- Check whether `just test interop --all` or any relay integration tests expect `Old` or `TooFarBehind` from idle expiry rather than `Evicted` and update them to assert recovery / `Evicted`.

Public API: additive/deprecation only (deprecates `moq_relay::cache::Cache::duration`, `moq_net::origin::Config::cache_duration`, and `moq_net::broadcast::Info::cache_duration`; removal is in `0.23.0`). Behavior change: `moq-relay`'s `[cache] duration` (`--cache-duration` / `MOQ_CACHE_DURATION`) governs idle cache reclamation only and no longer clamps track `max_age`, and unrecovered idle reclamation surfaces `StreamError::Evicted` (`Evicted` in JS) instead of `StreamError::Old` (`TooFarBehind` in JS). Wire: none.

## Related

- [Remove deprecated cache_duration fields](/quest/0.23.0/cache-duration-remove.md) - deletes the deprecated fields in `0.23.0`

- [Tiered RAM-governed live-group cache and warm-start head](/quest/m3/unbounded-groups/dynamic-tail.md) - sibling RAM-governed cache tiering work
- [Group flights in @moq/net](/quest/m3/unbounded-groups/js-flights.md) - enables JS readers to recover idle-evicted groups via flights
- [Relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) - reads `Pool::expiry()` for consumer-pin and history-floor bounds
