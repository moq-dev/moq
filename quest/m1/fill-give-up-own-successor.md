# [S] A fill's stale give-up judges each missing key by its own successor

## Goal

A reader's missing-run give-up (`Misses` in `rs/moq-net/src/model/track/miss.rs`, the stale split near `give_up_stale`; `#askFills` and the fill give-up in `js/net/src/track.ts`) gives up a key only once that key is past its budget as its own successor judges it. A run whose newest key is stale, but which holds a group the cache let go of (a departed record) that landed late, keeps asking for the keys below that group while its arrival keeps them fresh, as a reader judging each key alone would.

## Plan

Found reviewing [moq-dev/moq#9915](https://github.com/moq-dev/moq/pull/9915), which made the hand-out fold judge each gap this way (`TrackState::drifted_through`, `#allStale`). Both give-up paths still judge a run by its newest key alone, on the premise that starts never rewind, which the wall clock breaks: a missing run holds no cached group, but can hold a departed one, which bounds the keys below it by its own arrival.

- Split each stale run at the departed records inside it and judge each stretch by its newest key, reusing `drifted_through` / `#allStale` where they fit, so the common run with none still costs one verdict.
- Extend the differential tests from #9915 (`a_fold_writes_off_only_keys_stale_by_their_own_successor` and its JS twin) to also check the keys a fill gives up as stale, or add a sibling over the same random landings with eviction.

Public API: none. Wire: none.

## Related

- [One steady broadcast stops growing the relay and the TS passthrough](/quest/m1/steady-broadcast-growth.md) - reworks the same records under pool pressure
