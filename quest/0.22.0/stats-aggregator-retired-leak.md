# [S] Fix unbounded retired-path memory leak in moq-stats aggregator and bound prefix subscriptions

## Goal

Fix the verified unbounded memory leak and live-path contract violation in `rs/moq-stats/src/aggregate.rs`, cap concurrent `<prefix>/prefix.json` subscriptions in `rs/moq-stats/src/produce.rs`, and tighten `js/stats` schema validation ahead of `0.23.0`:

1. **Unbounded `retired` path leak & dead-path pollution (`rs/moq-stats/src/aggregate.rs:441-470, 719-725, 922-944`):** When a node departs (grace expires in `Node::fold_expired`) or restarts (`Node::settle_adopted`), `Bucketed::contribute` folds every `(tier, path)` into `self.retired[tier].paths` permanently because `Usage` inherits `STICKY = true` and `retired` is never pruned. Keep retired per-path contributions only while at least one live node still reports that path (preserving the `Consumer` guarantee that merged per-path counters never regress while a broadcast is live across multiple nodes), and prune a retired path as soon as no live node reports it (keeping cumulative tier `totals` in `retired`, keeping `Bucket::paths` live-only per `rs/moq-stats/src/lib.rs:199`, and bounding `self.retired` to `O(tiers + live_paths)`).
2. **Uncapped `<prefix>/prefix.json` subscriptions (`rs/moq-stats/src/produce.rs:1530-1615`):** Enforce a documented cap on concurrent active `self.prefixes` subscriptions (matching `max_buckets`) so a stats subscriber cannot force unbounded per-tick `O(prefixes * traffic)` scans and serialization.
3. **`js/stats` schema strictness (`js/stats/src/frame.ts:141, 156-169`):** Tighten `AnnouncedSchema` to non-negative safe integers (matching Rust `Option<u64>`) and replace `z.record(z.string(), ...)` on `PrefixSchema.children`, `BucketSchema.paths`/`labels`, and `tiers` so `"__proto__"` keys are not silently dropped.

Non-goals: removing dead `TrafficSchema.dropped.datagrams` (already tracked in [cross-language-parity-fixes.md](/quest/0.22.0/cross-language-parity-fixes.md)); changing the single-node stats broadcast layout settled in `#15047`.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix the unbounded `moq-stats` aggregator leak, prefix cap, and JS schema strictness in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`rs/moq-stats/src/aggregate.rs`:**
   - Keep cumulative tier `totals` sticky in `self.retired`, retain retired per-path traffic only while at least one live node still reports that `(tier, path)` (so merged counters for multi-node live broadcasts never regress when one node departs), and prune each retired `(tier, path)` entry once the last live node stops reporting it (keeping `Bucket::paths` live-only and `self.retired` bounded to `O(tiers + live_paths)`).
   - Add two tests: (a) a multi-node live-path monotonicity test where relays A (10 GB) and B (2 GB) serve `live/cam`, A departs and its grace expires, and merged `live/cam` stays `>= 12 GB` until B also drops `live/cam` (at which point `live/cam` disappears from `retired` and `Bucket::paths`); (b) a soak/property test simulating hundreds of node departures/restarts with distinct ended paths asserting `retired` stays `O(tiers)` while tier totals remain monotonic.
2. **`rs/moq-stats/src/produce.rs`:**
   - Bound concurrent `self.prefixes` entries with a documented limit (consistent with `max_buckets`), refusing excess prefix requests cleanly without harming existing subscribers.
   - Add a unit test verifying the prefix cap refuses excess concurrent subscriptions.
3. **`js/stats/src/frame.ts`:**
   - Tighten `AnnouncedSchema` to non-negative safe integer (`counter` / `z.number().int().nonnegative().lte(Number.MAX_SAFE_INTEGER)`), preserve/validate `"__proto__"` keys on map fields, and add unit tests in `js/stats`.
4. **Verify:** Run `just rs fast moq-stats`, `just js fast stats`, and `just check`.

Public API: none. Wire: none.

## Related

- [Fix cross-language JSON, MSF, stats, and FFI wrapper parity gaps ahead of 0.23.0](/quest/0.22.0/cross-language-parity-fixes.md) - sibling `js/stats` fix
