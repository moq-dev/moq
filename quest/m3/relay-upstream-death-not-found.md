# [M] A relay whose upstream session dies doesn't answer pending fills "not found"

## Goal

When a relay's upstream session ends while its readers wait on fills, those readers get an answer that says the route failed (such as `unroutable`), never `not found`. A downstream copy then never records groups as lost just because one hop's link died, and reads them again over the next route.

## Plan

Seen while tracing `moq-relay::drills bursts_cross_a_flapping_peer::impaired` (seed `11602217822285304829`, [moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984)). The edge's peer session idled out with fills for groups 0..28 still owed. The edge's miss gave them all up (`Hole::missed(None)` in `give_up_judged`, `rs/moq-net/src/model/track/miss.rs`), because once the feed is over `TrackState::unfed` calls every hole "never". The edge's publisher then sent `SUBSCRIBE_DROP` with `NotFound`, and the subscriber's `RangeFills` read it as `Refusal::dropped` with `lost = true` and called `FillGroups::drop_groups`. The subscriber's copy now records those groups as gone for good. Yet the publisher still held every one of them, and they recovered after the route came back.

The drill passes anyway, because the route's withdrawal takes the subscriber's copy with it. A copy that outlives the route would keep the false loss, which breaks AGENTS.md's rule that caching must never break stream correctness: what a subscription delivers must not depend on one hop's link.

Start from `immediate_misses` in `miss.rs` and `TrackState::nothing_arrives` in `rs/moq-net/src/model/track.rs`. A feed that ended because its session failed should refuse what it still owes (`refuse_groups`, which a later reader asks again) rather than give it up. Only a publisher's own end or drop should give groups up. Cover it with a moq-net unit test in which a copy's session aborts while a fill is owed. Check the drill still passes in both lanes.
