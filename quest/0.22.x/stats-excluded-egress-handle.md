# [S] Expose an atomic delivered-egress handle for an excluded stats prefix

## Goal

Registering an opt-in excluded-egress prefix and tier on `moq_net::stats::Config` returns a cloneable atomic counter handle that aggregates outgoing delivered frame payload bytes for that excluded subtree and tier (reusing `Writer::bill` stream delivery offsets, including partial delivery and resets), while keeping excluded paths completely out of ordinary per-path/per-label counters, stats reports, and feedback loops, exposing only a byte total with no path names, peer labels, or content.

Non-goals: publishing excluded traffic in `moq-stats` reports, exposing path/label/content breakdowns for excluded traffic, or adding string-based `(prefix, tier)` lookups on `Registry`.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11946](https://github.com/moq-dev/moq/issues/11946)): ✅ return a cloneable atomic counter handle when registering an excluded-egress prefix and tier on `moq_net::stats::Config` (rejected: `(prefix, tier)` string lookup on `Registry`).

Guidance:

1. **Registration handle on `moq_net::stats::Config` (`rs/moq-net/src/stats.rs`)**:
   - Add a small cloneable read-only handle type (e.g. `ExcludedEgress` or `DeliveredBytes` wrapping `Arc<AtomicU64>`, with a `bytes(&self) -> u64` / `load()` accessor) and a registration method on `Config` (e.g. `pub fn track_excluded_egress(&mut self, prefix: Prefix, tier: Tier) -> ...`, or rooted counterpart if needed alongside `exclude` / `exclude_rooted`).
   - Keep the prefix excluded from ordinary `Registry` path/label/totals tracking (either auto-excluding or matching alongside `Config::exclude` / `Config::exclude_rooted` so it never creates a stats-of-stats feedback loop or populates `Registry::report()`).
2. **Wire through `Scope::meter` / `Writer::bill` (`rs/moq-net/src/stats.rs`)**:
   - Today an excluded path returns `None` from `self.counters()`, causing `Scope::is_tagged()` / `Writer::bill()` to skip `Delivery` accounting completely.
   - When an egress `Scope` matches a registered excluded `(prefix, tier)` rule (and `Side::Publisher`), attach only the matching `Arc<AtomicU64>` (or small list of matching handles) to `Meter` / `Bill` so `Writer::bill` still tracks stream delivery offsets (including partial deliveries before reset and complete deliveries), adding only the actually delivered outgoing frame payload bytes to the atomic counter(s) while touching zero ordinary `TierCounters`, `Account`, or `Registry::report()` entries.
   - Ensure ingress traffic, non-matching tiers, non-matching prefixes, and non-payload/announce/subscription counters do not bump the handle.
3. **Tests**:
   - Add unit and transport-level tests in `rs/moq-net/src/stats.rs` (and `moq-net` integration tests) verifying:
     - Excluded stats traffic (e.g. `.stats`) stays absent from `Registry::report()` totals, paths, and labels while the returned atomic handle records exact delivered outgoing frame payload bytes for the registered `(prefix, tier)`.
     - Partial delivery followed by stream reset counts only the delivered byte offset (reusing `Writer::bill` / `Delivery` semantics from [#8660](https://github.com/moq-dev/moq/pull/8660)), not buffered/unsent bytes.
     - Traffic on a different tier or outside the prefix does not increment the handle, and clones of the handle observe the same live total.
   - Run `just api-diff --deny rust`.

Public API: additive excluded-egress registration method and cloneable atomic counter handle in `moq_net::stats`. Wire: none.

## Closes

- [#11946](https://github.com/moq-dev/moq/issues/11946)
