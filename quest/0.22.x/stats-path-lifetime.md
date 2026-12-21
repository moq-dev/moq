# [S] Fold adjacent closed path readouts in moq-stats BucketTier

## Goal

Keep per-path counters monotonic across adjacent retire-and-reappear lifetimes within the same `moq-stats` bucket epoch by folding closed per-path readouts in `BucketTier`, without changing the public API or wire format, requiring an idle drain, or retaining unbounded path history.

Non-goals: changing aggregate bucket or node totals, adding public API or JSON wire fields, changing `js/stats` or `aggregate::Consumer` schemas, or retaining history past an idle drain.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12764](https://github.com/moq-dev/moq/issues/12764) and [moq-dev/moq#12787](https://github.com/moq-dev/moq/pull/12787#issuecomment-7899024504)):

- ✅ Fold adjacent closed path readouts in `BucketTier`: mirror `BucketTier::ended` / `ending` for labels (`rs/moq-stats/src/produce.rs:1168-1171,1300-1312`) so per-path `Traffic` counters stay monotonic across back-to-back lifetimes with zero public API, wire, `js/stats`, or `aggregate::Consumer` schema changes (rejected: additive `lifetime: Option<u64>` on `moq_stats::Usage`; breaking `0.23` split bucket-path struct; keeping current bucket-epoch semantics without folding).

Context: `moq_net::stats::Registry::report` (`rs/moq-net/src/stats.rs:1672-1700`) is the only place `shared.entries` is pruned, and it already marks every pruned `(path, tier)` readout `TrafficEntry::closed = true`, so no `moq-net` change is needed. In `moq-stats`, `BucketTrack::add_traffic` (`rs/moq-stats/src/produce.rs:1233-1256`) folds closed readouts into `BucketTier::folded` totals, while per-path rows in `tier.paths.entries` carry only the current readout. When a path retires on drain 1 (`bytes = 148`) and reappears on drains 2 and 3 (`bytes = 1751`, `1751`) within the same `BucketFrame::epoch`, per-path rows publish `148, 1751, 1751`, so a delta reader computes `148, 1603, 0` instead of `148, 1751, 1751`.

Mirroring `BucketTier`'s existing label folding (`ended` / `ending` at `rs/moq-stats/src/produce.rs:1168-1171,1300-1312`):

- **Producer (`rs/moq-stats/src/produce.rs`)**:
  - Add per-tier `ended_paths: HashMap<Path, (Traffic, Traffic)>` (or a small `(publisher, subscriber)` struct) and `ending_paths: Vec<(Path, (Traffic, Traffic))>` (both `#[serde(skip)]`) to `BucketTier`, storing only `path_row(entry.publisher)` and `path_row(entry.subscriber)` (never `announced`, so live `announced` timestamps stay untouched).
  - In `BucketTrack::add_traffic`, when `entry.closed` is true and either side moved (`publisher || subscriber`), record `(entry.path.clone(), (path_row(entry.publisher), path_row(entry.subscriber)))` in `tier.ending_paths`.
  - In `BucketTrack::publish`, after sorting `tier.paths.entries`:
    - Retain `ended_paths` entries ONLY while the path remains present in `tier.paths.entries` on the current drain (`ended_paths.retain(|path, _| paths.entries.binary_search_by(|row| row.0.cmp(path)).is_ok())`), dropping them immediately on the first idle drain so memory stays O(live + just-closed paths), matching `labels` and `NodePublisher::local` eviction on `slots.seen != tick` (`rs/moq-stats/src/produce.rs:1529-1532`).
    - Add any nonzero folded `publisher` or `subscriber` `Traffic` from `ended_paths` into the emitted `PathUsage` row before publishing (promoting `None` to `Some(folded)` if only the other side moved on the current drain). Because closed `TrafficEntry` readouts have `started == ended` on all pairs, `started - ended` live gauges remain exact.
    - Drain `ending_paths` into `ended_paths` after publishing so the current drain's closed readout is not double-counted on itself, and is added onto an adjacent lifetime on the next drain.
- **Verification (`rs/moq-stats`)**:
  - Add a paused-clock unit test reproducing [#12764](https://github.com/moq-dev/moq/issues/12764) with adjacent lifetimes (`148, 1751, 1751` bytes on the same path with no idle drain): verify published per-path rows advance monotonically (`148, 1899, 3650`), matching bucket totals.
  - Verify collapsed-frame delta preservation (a slow reader seeing only the first and final frames still observes total `3650`), immediate `ended_paths` eviction on the first idle drain (a subsequent lifetime starts fresh without carrying prior folded bytes), exact `started - ended` gauges and live `announced` timestamps when folding a closed lifetime into a live one, and `aggregate::Consumer::bucket` pass-through without schema changes.

Public API: none. Wire: none.

## Closes

- [#12764](https://github.com/moq-dev/moq/issues/12764)

## Related

- [Scope opt-in .stats per path level and bound Registry path cardinality](/quest/0.23/stats-scoped-per-level.md) - `0.23` relay `.stats` scoping and Registry cardinality work
