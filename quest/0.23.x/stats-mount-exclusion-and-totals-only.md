# [M] Add mount-target stats exclusion, tier-preserving aggregate registry, and totals-only moq_stats::Producer

## Goal

Allow a `moq-relay` / `moq-net` embedder to publish per-tier node totals without retaining per-path state or self-metering its own dynamically mounted report broadcast, via three strictly additive opt-in capabilities: resolved-mount-target exclusion matching, a tier-preserving aggregate `stats::Registry` mode, and a totals-only `moq_stats::Producer` mode.

Non-goals: changing billing identity for non-excluded mounted broadcasts (billing remains under the requested path); breaking `Registry::aggregate()`'s existing default-tier behavior in `0.23.x`; adding unbounded per-tier cardinality; changing the `totals.json` wire schema.

## Plan

Decided 2027-01-02 (afk, /quest-afk): ship strictly additive `0.23.x` opt-in modes in `rs/moq-net` and `rs/moq-stats` ahead of [moq-stats-core.md](/quest/0.24/rattle-mux/moq-stats-core.md) - eliminates custom downstream report publishers and self-metering loops without breaking `Registry::aggregate()` in `0.23` (alternatives: break `Registry::aggregate()` in `0.23.0`, or close).

### Verified baseline on `main`

- `rs/moq-net/src/model/origin/consumer.rs:1124` (and its post-`cutover-rs.md` Rattle `origin::Consumer` lookup equivalent): resolves a mounted broadcast from `named` (requested path) to `absolute` (resolved mount target) and bills egress under `named`.
- `rs/moq-net/src/stats.rs:1556,1688,1697,1744,1780`:
  - `Registry::aggregate(config)` (`:1556`) uses `Storage::Aggregate(Arc<Total>)`, collapsing every tier into `Tier::default()`.
  - `Registry::entry(path, tier)` (`:1688-1702`) matches `self.config.exclude` only against the passed requested `path` (`:1697`), so a report broadcast mounted under dynamic uplink roots is never excluded when `Config::exclude` names its internal mount target.
  - Session-wide transport byte counters (`:1744`) tick per frame sent over the session independently of broadcast-level exclusion.
- `rs/moq-stats/src/produce.rs:215-218`: `moq_stats::Producer` requires `registry.is_full()` and always creates `bucket.<epoch>.json` tracks and on-demand `prefix.json` handlers alongside `totals.json`.
- `rs/moq-net/src/stats/tests.rs`: contains `excluded_egress_isolated_by_prefix_side_and_tier`.

### Implementation steps

1. **Opt-in resolved-mount-target exclusion matching in `rs/moq-net::stats`:**
   - Keep billing for non-excluded mounted broadcasts under the requested `named` path (`origin::Consumer` lookup path), and preserve existing `Config::exclude` semantics unchanged (matching requested `named` paths only so existing embedders mounting customer-facing paths onto an excluded `internal/` prefix see zero silent metering change on a `0.23.x` upgrade).
   - Add an explicit opt-in `Config` option (e.g., `exclude_target` / `with_exclude_target(...)`) that matches excluded prefixes against the resolved mount target `absolute` path for exclusion decisions only, so a mounted internal report broadcast is excluded regardless of dynamic uplink mount prefixes without rebuilding `Relay`.
   - Document clearly in `rs/moq-net::stats` rustdoc that session-wide transport counters (`stats.rs:1744`) still tick for every report frame transmitted on the wire (a steady bounded cost, not runaway per-broadcast feedback).
2. **Opt-in tier-preserving aggregate registry in `rs/moq-net::stats`:**
   - Add an additive constructor or config mode (e.g. `Registry::aggregate_by_tier(config)` or `Config` option, preserving `Registry::aggregate(config)`'s exact `0.23.0` behavior) that retains zero per-path / per-label entries while preserving distinct per-`Tier` totals bounded strictly by `max_tiers` (`AGENTS.md`: never allow unbounded peer-controlled tier maps; overflow folds cleanly into the bounded overflow/default bucket per existing `Full` tier semantics).
   - Expose snapshot/totals reading cleanly for both `moq_stats::Producer` and direct embedder inspection without requiring `registry.report()` periodic draining.
3. **Totals-only `moq_stats::Producer` mode in `rs/moq-stats`:**
   - Add an additive totals-only constructor/config on `moq_stats::Producer` that accepts an aggregate / tier-preserving aggregate registry (lifting the `NotFull` guard at `rs/moq-stats/src/produce.rs:215-218` for totals-only mode), serves only `totals.json` (skipping `bucket.<epoch>.json` and `prefix.json` handlers), preserves deltas, `Refresh::with_ratio(8)`, `max_age(None)`, demand wakeup, and clean `finish()` on drain, and requires the report broadcast's mount target or path to be excluded (or verified unmetered).
4. **Verification & negative controls:**
   - Add tests alongside `excluded_egress_isolated_by_prefix_side_and_tier` in `rs/moq-net/src/stats/tests.rs`:
     - With opt-in target exclusion enabled, a mounted internal broadcast excluded by its resolved target path under dynamic mount prefixes bills zero publisher/subscriber broadcast traffic across both default and `"cluster"` tiers, while non-excluded mounted broadcasts still bill under their requested path (negative control fails if resolved-target exclusion is removed); with default `Config::exclude` (target exclusion off), customer-facing mounts onto an excluded internal target stay metered under their requested path.
     - Tier-preserving aggregate registry separates `""` and `"cluster"` tiers with zero per-path state and enforces `max_tiers` cleanly under excess distinct tiers.
   - Add `rs/moq-stats` tests verifying totals-only `Producer` serves `totals.json` with deltas, refresh ratio, demand wakeup, and clean `finish()` on an aggregate-by-tier registry while creating no `bucket.*` or `prefix.json` tracks.
   - Run `just api-diff --deny --changed=origin/main`, `just rs fast moq-net`, `just rs fast moq-stats`, and `just ci`.

Public API: additive (resolved-mount-target exclusion matching, tier-preserving aggregate `stats::Registry` mode, totals-only `moq_stats::Producer` mode). Wire: none.

## Closes

- [#15266](https://github.com/moq-dev/moq/issues/15266)

## Related

- [Graduate moq-stats aggregation and reporting core to native Rattle](/quest/0.24/rattle-mux/moq-stats-core.md) - related `0.24` Rattle stats graduation (will need to preserve these shipped `0.23.x` modes when replacing hand-written Rust)
