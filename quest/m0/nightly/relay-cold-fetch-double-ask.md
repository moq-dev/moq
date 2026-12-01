# [M] A cold relay asks upstream once for a fetched newest group

## Goal

A lite-07 fetch through a relay whose copy of the track is still cold asks the upstream once for the group: one bounded `SUBSCRIBE` and no fill beside it. The relay and moq-net session benches' lite-07 fetch cells (`rs/moq-net/benches/session/mod.rs`, `one upstream request per group`) pass again, and `rs/moq-net/tests/integration/fetch_fanout.rs` covers the newest-group case beside `a_cold_relay_asks_upstream_once_for_an_older_group`.

## Plan

Found in the 11-30 Nightly ([run 46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170)); bisected to [moq-dev/moq#9889](https://github.com/moq-dev/moq/pull/9889) (`91599df5d7` good, `1db84f856e` bad). It still fails on `main` at `ffeff63f93`:

```
cargo bench -p moq-net --features fuzz --bench session -- --test \
  'session_delivery_group_cost/moq-lite-07-wip/relays=1/publishers=1/broadcasts=1/viewers=1/.*fetch'
```

What a debug print in the lite subscriber showed: the bench's first round, a viewer fetching group 0 through a cold relay, opens two bidi streams upstream, both of type 2. One is the relay's bounded `SUBSCRIBE` from `TrackServe::register` (range `Absolute(group 0)` to `Time(0)`). The other is a `SubFillRun` for the same group 0. Every later round asks once, so 5 groups cost 6 requests.

The likely cause: while the relay's subscription is still establishing without demand, `TrackServe::poll` (`rs/moq-net/src/lite/subscriber.rs`, the `fed` match) sets the copy's feed to `Fed::none()`. `TrackState::bounded_misses` (`rs/moq-net/src/model/track/miss.rs`) then judges the fetched group a miss at once and asks a fill, even though the establishing `SUBSCRIBE` names that group. The older-group test passes because the copy there already knows a newer group.

Confirm that, then let the establishing request's own ranges count as fed while it opens. If subscribe accounting changes, run the `verify-subscribe` skill's model.

## Waiting

- Maintainer: how should a cold relay's fetch of the newest group reach upstream?
  - Count the establishing SUBSCRIBE's ranges as fed (Recommended) - one request per group, as #9889's older-group test already promises
  - Accept the extra fill and change the bench to expect one extra request per cold track - keeps the engine as is, at one wasted upstream request per cold fetch
