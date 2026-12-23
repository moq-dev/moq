# [S] Join cold-relay moq-transport and moq-lite-01/02 viewers at the live edge

## Goal

A viewer joining a live broadcast on `moq-transport-18`, `-20`, `-22`, `-23`,
`moq-lite-01`, or `moq-lite-02` through a cold relay in `rs/moq-net` starts at
the newest group reported by upstream and pulls only the live edge upstream,
never replaying roughly 30 s of old media on join.

Non-goals: hand-written `js/net` (retiring in `0.23` per
[retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md));
wire format or public API changes.

## Plan

Imported 2026-12-22 from
[#13275](https://github.com/moq-dev/moq/issues/13275).

Decided 2026-12-22 (maintainer, `/quest-import` of
[#13275](https://github.com/moq-dev/moq/issues/13275)):
- ✅ Fix `moq-transport` (18/20/22/23) AND make `moq-lite-01/02` join live at
  the newest group reported by upstream (rejected: fixing `moq-transport` only
  and leaving `moq-lite-01/02` replaying history).
- ✅ Rust-only (`rs/moq-net`), skipping hand-written `js/net` because `js/net`
  is retiring in `0.23` per
  [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)
  (rejected: mirroring the fix into hand-written `js/net`).

### Verified root causes on `main`

1. **`moq-transport` (18/20/22/23) on a cold relay** (culprit
   [moq-dev/moq#9293](https://github.com/moq-dev/moq/pull/9293)):
   - `live_edge` (`rs/moq-net/src/ietf/publisher.rs:9394-9413`) reads
     `track.reported_object()` (`rs/moq-net/src/model/track/consumer.rs:417`)
     and `cached_edge(track)` (`rs/moq-net/src/ietf/publisher.rs:9539-9582`),
     ignoring `track.reported_frame()` (`consumer.rs:426`). When upstream is
     `moq-lite`, `SUBSCRIBE_OK` / `SUBSCRIBE_START` reports a group/frame
     position without an egress Object ID, so `reported_object()` is `None` and
     on a cold copy before any group arrives `live_edge` returns
     `LiveEdge::default()` (`latest: None`, `largest: None`, `next: None`).
   - `ServeRange::request` (`rs/moq-net/src/ietf/publisher.rs:9682-9697`,
     called on initial subscribe at line 2621 and on filter updates in
     `TrackServe::update_range` at line 7385) treats `edge.latest == None` as
     not live and replaces the `live_join` with `Location { group: 0, object: 0 }`,
     asking upstream to replay retained history.
   - `TrackServe::new` (`rs/moq-net/src/ietf/publisher.rs:7276-7288`) computes
     `floor` from `track.latest_key().unwrap_or(0)` when `range.start` is
     `None`, so a cold copy falls back to floor `0` instead of consulting
     `track.peek_largest()`.
2. **`moq-lite-01` and `moq-lite-02`**:
   - `Subscribe::decode_msg` (`rs/moq-net/src/lite/subscribe.rs:226-233`,
     comment at line 27) decodes Lite01/02 with `max_delay: None` and
     `Range::OPEN` (`start: None`).
   - `Bounds::legacy` (`rs/moq-net/src/lite/publisher.rs:3974-3980`) maps
     `max_delay: None` to `Start::Oldest`, which `Bounds::new`
     (`lite/publisher.rs:3878`) applies to the absent start, pulling retained
     history from upstream.
   - When `SubscribeServe` builds `TrackRun`
     (`rs/moq-net/src/lite/publisher.rs:2680-2685`), `Version::Lite01 | Version::Lite02`
     skips `.max(track.latest_key()).max(track.peek_largest().map(|largest| largest.group))`
     ([moq-dev/moq#7737](https://github.com/moq-dev/moq/pull/7737) fixed
     `lite-03/04` only).

### Implementation

1. **`moq-transport` (`rs/moq-net/src/ietf/publisher.rs`)**:
   - In `live_edge` (lines 9394-9413), when `track.reported_frame()` reports a
     group newer than `cached.latest` (including on a cold copy where
     `cached.latest` is `None` AND on a warm-but-stale relay copy holding an
     older cached group), advance the whole live edge to that reported group:
     set `latest = Some(reported_group)`, clear stale `largest` to `None`
     (since a lite report has no egress Object ID for that group), and set
     `next = Some(Location { group: reported_group, object: 0 })`. Updating
     `largest` and `next` together with `latest` keeps `Filter::NextObject`
     (which reads `edge.next`) and `Filter::Relative(0 | 1)` (which reads
     `edge.largest.map(|l| l.group).or(edge.latest)` at lines 9754-9756) at or
     above `edge.latest`, so `ServeRange::request` (lines 9682-9697) keeps
     `live_join` on both cold and stale-warm copies instead of pulling history
     from the old cached group or group `0`.
   - Document the `SUBSCRIBE_OK` empty-`largest` caveat in code: because a lite
     report carries no egress Object ID, `edge.largest` stays `None` (so
     `SUBSCRIBE_OK` at lines 2282-2287 sends an empty `largest` rather than an
     older cached group), `edge.next` falls back to
     `Location { group: reported_group, object: 0 }`, and `Filter::NextObject`
     delivers the whole current group rather than skipping its head.
   - In `TrackServe::new` (lines 7276-7288), include
     `track.peek_largest().map(|largest| largest.group)` when computing the
     default `floor` (matching `lite/publisher.rs:2682-2684`).
   - Cover filter updates on a cold or stale-warm copy in
     `TrackServe::update_range` (lines 7363-7445): resolve against the updated
     `live_edge(&cache)` so `range.request(...)` keeps `live_join` and `floor`
     does not drop to an older cached group or `0` on live filters (preserving
     draft-20's explicit `Filter::Unfiltered` widen-to-0 behavior at lines
     7370-7374).
2. **`moq-lite-01/02` (`rs/moq-net/src/lite/publisher.rs`)**:
   - In `Bounds::legacy` (lines 3974-3980) and `Bounds::new` (line 3878), map
     `Version::Lite01 | Version::Lite02`'s absent start to a live join
     (`Start::Live { min: Some(Duration::ZERO), max: None }`) instead of
     `Start::Oldest`, so upstream does not replay retained history and nothing
     expires short of the publisher's max age.
   - At lines 2680-2685, remove the `Version::Lite01 | Version::Lite02`
     exception so Lite01/02 also raise `latest` to `track.latest_key()` and
     `track.peek_largest().map(|largest| largest.group)` before `cursor_floor`
     (line 153). Update stale comments at lines 143-152 and 3966-3973.
   - Update the existing tests whose `lite-01/02` expectations read history
     (including `a_pending_subscribe_joins_the_newest_group_once_resolved`
     at `rs/moq-net/src/lite/publisher/tests.rs:1469-1470`,
     `rejoin_during_the_cancel_skips_the_cache` at
     `rs/moq-net/tests/integration/rejoin.rs:401-415`,
     `rejoin_never_hands_the_cached_group_before_the_answer` at
     `rs/moq-net/tests/integration/rejoin.rs:438-445`, and any remaining
     `lite-01/02` unit or integration tests expecting `Start::Oldest` history
     replay).

### Verification

- Extend `a_legacy_viewer_beating_a_relay_copy_joins_at_the_live_edge` in
  `rs/moq-net/tests/integration/widened_max_age.rs:454-494` to cover
  `moq-transport-18`, `moq-transport-20`, `moq-transport-22`,
  `moq-transport-23`, `moq-lite-01`, and `moq-lite-02` alongside
  `moq-lite-03` and `moq-lite-04`, asserting both the groups received by the
  viewer (only the newest group, no history) and the upstream range requested
  from the publisher (live edge only, no history replay pulled upstream).
- Add tests covering:
  - A `REQUEST_UPDATE` filter update on a cold `moq-transport` copy.
  - A warm-but-stale relay copy (e.g. holding cached group 3 while upstream
    `SUBSCRIBE_START` reports group 9 before delivery) joined by
    `moq-transport` with `Filter::NextObject` and `Filter::Relative(1)` (and
    via `REQUEST_UPDATE`), verifying `live_join` is preserved and no history
    from group 3 is pulled upstream.
- Run `rs/moq-net` unit and integration tests and `just test interop --all`.

Public API: none. Wire: none.

## Closes

- [#13275](https://github.com/moq-dev/moq/issues/13275)

## Related

- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - why hand-written `js/net` is skipped
- [moq-dev/moq#9293](https://github.com/moq-dev/moq/pull/9293) - merged PR that introduced the `moq-transport` cold-copy floor/live-edge bug
- [moq-dev/moq#7737](https://github.com/moq-dev/moq/pull/7737) - merged PR that fixed unresolved live join for `moq-lite-03/04` only
- [moq-dev/moq#12405](https://github.com/moq-dev/moq/pull/12405) - open PR touching `rs/moq-net/src/lite/publisher.rs`
- [moq-dev/moq#12885](https://github.com/moq-dev/moq/pull/12885) - open PR touching `rs/moq-net` timed-track APIs
- [moq-dev/moq#13211](https://github.com/moq-dev/moq/pull/13211) - open PR bounding `SUBSCRIBE_DROP` bursts in `moq-net`
- [moq-dev/moq#13242](https://github.com/moq-dev/moq/pull/13242) - open PR touching `rs/moq-net/src/lite/publisher.rs` range placement
- [moq-dev/moq#13248](https://github.com/moq-dev/moq/pull/13248) - open PR touching `rs/moq-net` compressed group shedding
