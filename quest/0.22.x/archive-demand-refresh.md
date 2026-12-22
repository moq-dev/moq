# [S] Gate archive LIST polling on reader demand

## Goal

An archive nobody is reading makes no periodic LIST requests, and a new reader still sees the latest stored objects.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12808](https://github.com/moq-dev/moq/issues/12808)):
- ✅ Refresh only while something reads the archive, and refresh once immediately when a reader arrives (rejected: exponential backoff, whose thresholds have no basis; a manifest object, which changes the stored format and requires overwrites that create-only recorders avoid; closing).
- Accepted trade-off: a track added while nobody reads is discovered only when the next reader arrives (subscribing to an already-known track such as `catalog.json` wakes demand and runs the immediate refresh).

Guidance:

1. **Demand-gated refresh loop (`rs/moq-archive/src/consumer/mod.rs`)**:
   - `Consumer::open` keeps its initial `refresh()` so every stored track exists on `broadcast` before serving.
   - In `Consumer::serve` (`rs/moq-archive/src/consumer/mod.rs:243`), watch `self.broadcast.demand()` (`rs/moq-net/src/model/broadcast.rs:451`; `track::Producer::demand()` at `rs/moq-net/src/model/track/producer.rs:1540`, already used for backfill cancellation in `rs/moq-archive/src/consumer/track.rs:697`).
   - While demand is `false`, do not arm the `self.refresh` timer (`rs/moq-archive/src/consumer/mod.rs:90`, 1 s default; also configurable via `rs/moq-cli/src/archive.rs:47`), so no prefix LIST (`:375`), per-track LIST (`:417`), or skip LIST (`:424`) runs while idle.
   - Track when the last listing completed. When demand transitions from `false` to `true` and `!self.ended`, trigger `refresh()` immediately if at least `self.refresh` has elapsed since the last listing; otherwise arm the timer for the remaining interval so rapid short-lived readers never issue more LISTs than the fixed `self.refresh` cadence. While demand stays `true`, continue refreshing at `self.refresh` intervals.
   - Preserve in-flight refresh handling: never discard a listing already underway when demand drops, and cancel only the idle sleep between refreshes. Handle `Finisher::finish()` cleanly when triggered while idle (either deferring the final `finished = true` listing until the next reader arrives so idle archives still emit zero LISTs, or finalizing without looping).
2. **Bounded catch-up, open-group safety, and fresh live edge after idle (`rs/moq-archive/src/consumer/mod.rs`, `track.rs`)**:
   - **No full-history download on idle wake-up**: in `refresh()` (`rs/moq-archive/src/consumer/mod.rs:433-475`), keep ordered delivery of every newly listed object during continuously active refreshes (preserving `rs/moq-archive/src/consumer/tests.rs:2848-2883`). When resuming from an idle pause, however, index every newly listed object in `Index` so on-demand fills can serve history, GET and feed only the newest stored group (as the `started == false` backwards walk does), and do not let `Live::push` (`rs/moq-archive/src/consumer/track.rs:187-191`) record a `Hole` over the indexed intermediate groups it skipped feeding.
   - **Abort stale open groups without hiding stored history**: if an unsealed track held an unfinished `self.open` group before going idle and the wake-up jumps past unseen continuations or a later group, abort only the live copy (`group.abort()` via `open.feed.take()`, as `rs/moq-archive/src/consumer/track.rs:301-306` does) so `Live::entry` never fails the broadcast with `Error::Sequence` and `close(None)` never finishes a truncated partial group as whole, while leaving stored objects fillable on demand; call `drop_groups` (`self.lost(open.sequence)`) only when the index/store confirms a continuation was actually pruned.
   - **No stale pre-idle live edge**: while an unsealed archive is idle past `self.refresh`, do not let a new live join (`Start::LATEST`) immediately receive a pre-idle cached group before the wake-up refresh finishes. Expire or evict the cached pre-idle live-edge group once idle exceeds `self.refresh` (using `moq-net`'s `#[cfg(feature = "_archive")]` expiry/eviction hooks, see `rs/moq-net/src/model/track/subscriber.rs:556` and `state.rs:3388-3412`, keeping it intact while demand is active or once sealed) and hold fills for that expired live-edge key until the wake-up refresh has been applied, so the arriving live join waits for the wake-up refresh to publish the latest stored group (or re-publish the same group if nothing new was written while idle), while history fills still serve older groups from the store.
3. **Tests (`rs/moq-archive/src/consumer/tests.rs`)**:
   - Using `Mock::take` (`rs/moq-archive/src/mock.rs`), verify that an open unsealed archive with no readers emits zero LIST operations across multiple refresh intervals, and that rapid readers arriving within `self.refresh` do not exceed the `self.refresh` LIST rate.
   - Verify that when many objects (and a new track) are written while idle and a live reader then arrives after `self.refresh`, `Consumer` refreshes immediately, fetches only the newest stored group (not every intermediate object), serves that latest group rather than the stale pre-idle group, still serves the previously open group and an intermediate missed group via on-demand fills, and stops listing again once all readers leave.
   - Verify that waking after an idle longer than `--retention` when an open group's continuations were pruned aborts/drops only that truncated group instead of failing the broadcast with `Error::Sequence` or finishing it as whole.
   - Update any existing `consumer/tests.rs` cases that assumed polling occurred with no active track subscriber.

Public API: none (`Config::refresh` and `moq-cli import archive --refresh` keep their names and 1 s default, now governing the active refresh cadence). Wire: none (stored archive layout unchanged).

## Closes

- [#12808](https://github.com/moq-dev/moq/issues/12808)

## Related

- [Archive reads count their store round trips](/quest/0.24/archive-store-bench.md) - measures LIST and GET round trips for `moq_archive::Consumer`
