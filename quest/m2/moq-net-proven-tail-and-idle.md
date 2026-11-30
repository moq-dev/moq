# [S] Keep a debt-evicted unfinished group from settling a received copy's end

## Goal

Evicting an unfinished group below a received copy's declared end never turns a later failure into a clean end: `TrackState::is_settled()` and `poll_outcome` in `rs/moq-net/src/model/track.rs` (and the JS mirror in `js/net/src/track.ts`) judge the end the same way whether or not the cache evicted that group.

The rest of the original quest (proven `lite-07` arrivals, one non-`07` timer, joins and completion held until the session settles, idle teardown, `tail_floor`/`find_landable` floors) landed in [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958).

## Plan

- `Slot::is_settled` already holds the end open for an aborted unfinished live group ("a session that died mid-group delivered less than the end promised"). `evict_group` removes the slot from `lookup`, so `is_settled()` and `poll_outcome` stop seeing it: the end latches clean, and a later track abort reads as a clean end.
- Eviction aborts the group itself, which stops its upstream stream, so nothing is left to say whether upstream would have finished it. Holding the end open therefore cannot settle on its own.

## Waiting

- Maintainer: the cache's pool debt evicts an unfinished group below a received copy's declared end, and `is_settled()` then latches the end clean, so a later track abort reads as a clean end. Eviction aborts the group and stops its upstream stream, so whether upstream would have finished it is unknowable. What should the end do?
  - Decline (Recommended) - keep today's behavior and delete this quest: the eviction is the cache's own cut, readers holding the group already see it abort, and the case needs debt eviction of an arriving group plus a later track abort
  - Record the cut - remember the lowest evicted unfinished key below the end so `is_settled()` never latches and `poll_outcome` pends: a later abort reports the error, but `closed()` resolves only once the track aborts or drops
  - Never evict an arriving group below a declared end - exempt it from debt eviction until it finishes: keeps the end truthful but lets a stalled stream pin pool memory past the debt bound

## Related

- [Proven subscription tails share one memory budget](/quest/m3/proven-tail-shared-budget.md) - shared pool eviction across proven tails
- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - sibling `TrackState` root-cause fix
