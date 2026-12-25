# [S] Prune TrackEntry::capped, cap moq-watch buffer bytes, and bound WEBSOCKET_WON

## Goal

Eliminate three unbounded in-memory growth paths in Rust: `TrackEntry::capped` on long-lived lite-07 relay subscriptions, `moq-watch`'s encoded frame `Buffer`, and `moq-tokio`'s process-global `WEBSOCKET_WON` host set.

## Plan

Verified state on `main`:
- `rs/moq-net/src/lite/subscriber/state.rs:235,272-278` (callers `rs/moq-net/src/lite/subscriber/subscribe.rs:988,1241`): `TrackEntry::capped: HashSet<u64>` inserts `cap.group` on every mid-group cap across route failovers, and never removes finished or superseded groups for the lifetime of the subscription.
- `rs/moq-watch/src/buffer.rs:10,61-65,129` and `rs/moq-watch/src/video/decode.rs:309`: `Buffer` tracks `bytes` for tracing only; shedding checks only timestamp span (`segment.span() > retention(held).max(DELAY_MAX)`), allowing dense bursts or repeated-PTS frames within 10 s to grow RAM unboundedly.
- `rs/moq-tokio/src/websocket.rs:305,496`: process-global `WEBSOCKET_WON: LazyLock<Mutex<HashSet<(String, u16)>>>` inserts `(host, port)` on WebSocket fallback wins and has no capacity bound or eviction for one-shot `Client::connect` callers dialing many distinct hosts.

Implementation:
- **Prune `TrackEntry::capped` (`rs/moq-net/src/lite/subscriber/`)**: remove a group ID from `entry.capped` when that group finishes/aborts, and prune entries strictly below the subscription's oldest active/retained group horizon on updates/advances so `capped` stays bounded by live in-flight groups.
- **Byte cap on `moq-watch` `Buffer` (`rs/moq-watch/src/buffer.rs`, `video/decode.rs`)**: enforce a documented byte ceiling alongside the duration span check (e.g. shedding oldest GOPs / frames down to the newest keyframe when `buffer.bytes` exceeds the cap, matching the existing skip path), without breaking normal high-bitrate playback.
- **Bound `WEBSOCKET_WON` (`rs/moq-tokio/src/websocket.rs`)**: replace the unbounded `HashSet` with a small bounded LRU / FIFO-capped map (e.g. 256–1,024 entries) so static memory stays strictly bounded regardless of distinct dialed hosts.

Verification:
- Unit tests in each crate:
  - `moq-net`: repeated mid-group caps over advancing group sequences leave `TrackEntry::capped` bounded (finished/past groups removed).
  - `moq-watch`: pushing oversized or repeated-timestamp frames within `DELAY_MAX` triggers byte-cap shedding and keeps `buffer.bytes` bounded.
  - `moq-tokio`: recording more than the cap of distinct `(host, port)` WebSocket fallback wins evicts oldest entries and never exceeds the cap.
- Run `quest gate cargo test -p moq-net -p moq-watch -p moq-tokio`.

Public API: none. Wire: none.

## Related

- [Spike: bounded groups and group-boundary failover in moq-net](/quest/0.24/moq-net-bounded-groups-spike.md) - evaluates replacing mid-group failover in a later cycle; pruning `TrackEntry::capped` fixes the `0.22` leak now
