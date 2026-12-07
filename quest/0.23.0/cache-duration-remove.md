# [XS] Remove deprecated cache_duration fields from moq-relay and moq-net

## Goal

Remove the deprecated `moq_relay::cache::Cache::duration`, `moq_net::origin::Config::cache_duration`, and `moq_net::broadcast::Info::cache_duration` fields (and any remaining `max_age` clamping helpers left deprecated during `phase = "additive"`), updating `rs/moq-relay/MIGRATE.md`, `rs/moq-net/MIGRATE.md`, and docs.

Non-goals: changing idle eviction verdicts or `[cache] duration` idle-window behavior (already handled by [idle-expiry-evicted](/quest/m3/idle-expiry-evicted.md)).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ split the breaking field removal out of [idle-expiry-evicted](/quest/m3/idle-expiry-evicted.md) into `0.23.0` so the patch-safe live-eviction bugfix lands during `phase = "additive"` without waiting for `phase = "api"` (rejected: holding the eviction fix until `0.23.0`).

Steps:
- Delete `moq_relay::cache::Cache::duration` (`rs/moq-relay/src/cache.rs`), `moq_net::origin::Config::cache_duration` (`rs/moq-net/src/model/origin.rs`), and `moq_net::broadcast::Info::cache_duration` (`rs/moq-net/src/model/broadcast.rs`) along with any deprecated shims or migration tests.
- Mark `!` in the PR title and note in `## Impact` to read `cache.pool.expiry()` for the idle window.

Public API: breaking in `moq-relay` and `moq-net`. Wire: none.

## Related

- [Pool idle expiry evicts instead of failing Old](/quest/m3/idle-expiry-evicted.md) - patch-safe behavior fix that stops clamping `max_age` and deprecates these fields
