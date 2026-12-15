# [S] Opt-in cardinality-bounded per-track subscriber activity on moq_net::stats::Registry

## Goal

`moq_net::stats::Registry` passively tracks opt-in, cardinality-bounded per-`(broadcast, track)` subscriber activity (`subscriptions_started` / `subscriptions_ended`, plus optional single-node active duration) without creating track demand, and exposes it on `Registry::report` via a separate opt-in knob with its own per-broadcast cap on `moq_net::stats::Config` with zero default collection overhead and without changing `moq_stats::Usage` (`Copy`) or 1-second `moq-stats` wire buckets in `0.22.x`.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11997](https://github.com/moq-dev/moq/issues/11997)):
- ✅ Opt-in, cardinality-bounded per-`(broadcast, track)` subscriber activity readout on `moq_net::stats::Registry` / `Report` only, keeping per-track rows off 1-second `moq-stats` buckets and leaving `moq_stats::Usage` `Copy` unchanged in `0.22.x` (rejected: publishing per-track rows over the wire in `moq-stats`/`@moq/stats`; closing in favor of `Session::tracks` + `moq_transcode::active::Consumer`).
- ✅ Separate opt-in knob with its own per-broadcast cap on `moq_net::stats::Config` (rejected: reusing `Config::tracks`).

Verified state on `main` (`2f7773b6e6`):
- `rs/moq-net/src/stats.rs:1209-1251` (`Config`) already exposes `pub tracks: bool` (default `false`) and `Config::with_tracks(bool)`, which currently enables per-session egress `TrackEntry` (`rs/moq-net/src/stats.rs:1170-1200`) read via `Session::tracks()` / `Session::track()` (`rs/moq-net/src/stats.rs:2203-2231`).
- `rs/moq-net/src/stats.rs:1109-1114` (`Report`) currently holds only `pub traffic: Vec<TrafficEntry>` (per-`(broadcast, tier)`) and `pub sessions: Vec<SessionEntry>` (per-`(tier, root, label)`), filled and pruned in `Registry::report(&self, report: &mut Report, now: Instant)` (`rs/moq-net/src/stats.rs:1560-1625`), where `BroadcastEntry` (`rs/moq-net/src/stats.rs:1309-1329`) is retired once `Arc::strong_count(entry) == 1` and all tier entries close.
- `rs/moq-net/src/model/broadcast.rs:1264-1268` narrows egress payload lookups with `self.stats.track(name)` (`rs/moq-net/src/stats.rs:3022-3046`), leaving metadata-only lookups un-narrowed; `Scope::subscribe` (`rs/moq-net/src/stats.rs:3094-3114`) is called when an egress `track::Subscriber` resolves a live subscription (`rs/moq-net/src/model/track/consumer.rs:1268`) or transitions a fetch to live (`rs/moq-net/src/model/track/subscriber.rs:2272`), and on ingress when a `track::Producer` publishes (`rs/moq-net/src/model/track/producer.rs:447-453,1957-1964`). `Scope::read_datagrams` (`rs/moq-net/src/stats.rs:3056-3058`) separately tracks demand-adding datagram readers on `Session::tracks`.
- `rs/moq-stats/src/lib.rs:108-120` defines `Usage` as `Copy` and serializes 1-second bucket frames mirrored in `@moq/stats`; per the settled decision, neither `moq-stats` nor `@moq/stats` changes in `0.22.x`.

Implementation guidance:
- **Opt-in configuration and per-broadcast cardinality bound (`rs/moq-net/src/stats.rs`)**:
  - Add a separate opt-in knob with its own per-broadcast cap on `#[non_exhaustive] Config` (leaving existing `pub tracks: bool` and `with_tracks(bool)` strictly for per-session `Session::tracks()`, so operators wanting passive registry track activity do not pay per-session `inner.tracks` allocations and existing `with_tracks(true)` callers do not unexpectedly gain registry rows). When disabled (the default), `Scope::track` and `Scope::subscribe` must pay zero extra map lookups, locks, or allocations.
  - Enforce a strict per-broadcast track cardinality bound inside `BroadcastEntry` so dynamic catch-all `broadcast::Requests` handlers or hostile subscribers probing arbitrary track names cannot grow memory unboundedly. Once a broadcast reaches its per-broadcast track cap, do not insert additional distinct track keys (broadcast-level `TrafficEntry` counters remain exact; optionally report overflow or saturate cleanly).
  - Honor `Config::exclude` and `Config::exclude_rooted` so excluded broadcasts never allocate or report per-track activity entries.
- **Passive per-track activity tracking and `Registry::report` readout (`rs/moq-net/src/stats.rs`)**:
  - Hook passively into the existing egress `Scope::track(name)` -> `Scope::subscribe()` (and `Subscription::drop`) lifecycle (excluding metadata-only lookups and non-live fetches, consistent with `broadcast.rs:1264-1266` and `consumer.rs:1268`; decide cleanly whether demand-adding datagram readers via `Scope::read_datagrams` also participate and document it). Never hold or poll any `broadcast::Consumer` / `track::Consumer` handle from `Registry`.
  - Track per-`(broadcast, track)` (or per-`(broadcast, tier, track)` matching `Report::traffic`) `subscriptions_started: u64` and `subscriptions_ended: u64` (giving current live subscriber count `started - ended` and active state `started > ended`), plus optional single-node cumulative active duration (`Duration` accumulated on `0 -> 1` and `1 -> 0` active-subscriber edges using `kio::clock::Instant`, plus in-flight `now.saturating_duration_since(since)` when read in `Registry::report(..., now)` so no timer loop is needed).
  - Expose the opt-in rows on `#[non_exhaustive] Report` via a new `#[non_exhaustive]` entry type (for example `pub track_activity: Vec<TrackActivityEntry>` or similar non-colliding name), cleared at the start of `Registry::report` to reuse capacity across drains.
  - Prune per-track activity entries cleanly on broadcast retirement (emitting each entry's final `closed: true` readout once when unheld and dropping it from `BroadcastEntry`, matching `TrafficEntry::closed` at `rs/moq-net/src/stats.rs:1570-1596`, and leaving zero retained track state after the broadcast retires).
- **Verification**:
  - Add deterministic unit tests in `rs/moq-net/src/stats/tests.rs` (using `kio::clock::Manual` if exposing active duration) covering:
    1. Default `Config::new()` reports no per-track activity entries and performs no per-track allocation; `with_tracks(true)` alone leaves registry track activity empty, and enabling only the new registry track-activity knob leaves per-session `Session::tracks()` unpopulated.
    2. Opt-in active/idle transitions (`0 -> 1 -> 2 -> 1 -> 0` overlapping subscribers across multiple sessions on the same broadcast/track, `subscriptions_started` / `subscriptions_ended`, and cumulative active duration across multiple windows including mid-window reads).
    3. Per-broadcast track cardinality bound against a dynamic catch-all `broadcast::Requests` handler (or distinct track names past the cap): memory/entry count stays strictly bounded while broadcast-level counters remain exact.
    4. Pruning on broadcast retirement: final `closed: true` readout emitted once, followed by complete removal on the next `Registry::report`.
    5. **Zero-demand guarantee**: with a lazy producer / `broadcast::Requests` handler and a `track::Producer` checked via `track::Demand::wanted()`, repeatedly calling `Registry::report` never creates demand, never wakes the lazy producer, and never advances `track::Demand`.
    6. Excluded prefixes (`exclude` / `exclude_rooted`) stay absent from per-track activity.
  - Run `just api-diff --deny rust` to confirm additive-only compatibility in `moq-net` and confirm `moq_stats::Usage` remains `Copy` and unchanged.

Public API: additive opt-in per-track activity readout on `moq_net::stats::{Config, Report}` (Rust-only, `moq-net`); no changes to `moq-stats` or `@moq/stats`. Wire: none.

## Related

- [Expose an atomic delivered-egress handle for an excluded stats prefix](/quest/0.22.x/stats-excluded-egress-handle.md) - sibling `moq_net::stats` registry/config enhancement

## Closes

- [#11997](https://github.com/moq-dev/moq/issues/11997)
