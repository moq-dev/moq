# [M] Judge a JS relay's fetches by what its subscription feeds

## Goal

A `@moq/net` relay judges a lite-07 fetch's holes the way the Rust model does since [moq-dev/moq#9889](https://github.com/moq-dev/moq/pull/9889):

- A history read the copy already reached counts as no demand, so it never widens the upstream subscription. This is Rust's `Subscription::history` exclusion, which JS applies only at a track's own publisher (`Producer.#history` in `js/net/src/track.ts`).
- A fetch of a group outside every range of the relay's upstream subscription asks a fill at once rather than wait for a feed that never brings it, even while that subscription's start is still unanswered, as when its only range waits past the live edge. This is Rust's per-group `Fed`.
- A subscriber's own ranges are still awaited while the upstream catches up.
- A fetch on a copy no subscription feeds yet that reached nothing, such as a cold relay's, asks no fill beside the subscription it asks for, unless the track ended. Immediate fills apply only to history the copy reached, or to groups an existing subscription does not feed. This is Rust's `TrackState::bounded_misses`.

Mirror the Rust tests in `rs/moq-net/tests/integration/fetch_fanout.rs` (`a_fetch_outside_the_relays_subscription_is_filled`, `an_idle_relay_copy_answers_a_fetch`, `a_history_fetch_beside_a_waiting_past_edge_fetch_is_filled`, `a_cold_relay_asks_upstream_once_for_the_newest_group`) as JS tests over a relay.

## Plan

- Rust side: `TrackState::fed` and `Misses::fetch` in `rs/moq-net/src/model/track/miss.rs`, set from `SubStream::fed` in `rs/moq-net/src/lite/subscriber.rs`, and `Prefs::fetches` in `rs/moq-net/src/model/track/demand.rs`.
- A JS relay's copy has neither, and no test covers how it answers those fetches today: write the mirrored tests first.
