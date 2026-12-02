# [XS] Charge cache debt when a lite-07 publisher drops groups

## Goal

`Producer::drop_received` charges cache debt after `account_dropped`, so a `lite-07` publisher flooding disjoint `SUBSCRIBE_DROP` runs cannot exceed pool capacity, evict other broadcasts, or grow memory unboundedly when `expiry` is `None`.

Non-goals: changing the `moq-lite-07` wire format, changing public API, or altering `arrival_grace()` semantics.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10213](https://github.com/moq-dev/moq/issues/10213)):
- ✅ Place in `m2` so the `0.22.0` cut waits on fixing this remote peer-reachable DoS regression without blocking `release` backports (rejected: `m1` without gating the cut; dropping for post-cut).

Caused by:
- [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) - added `Producer::drop_received` (`rs/moq-net/src/model/track.rs`) calling `state.account_dropped(groups)` without `state.charge_debt()`.

Implementation guidance:
- Charge cache debt in `Producer::drop_received` (`rs/moq-net/src/model/track.rs`), matching siblings `skip_received` and `give_up`, **and** ensure drop-metadata debt sheds the receiving track's own `arrivals` and `lost` records before calling pool-wide `pool.reclaim_held()` (`charge_debt()` currently runs `pool.reclaim_held()` first, which lets a hostile drop flood evict another broadcast's held group head before shedding the attacker's own drop metadata).
- Add unit tests in `rs/moq-net` covering a `lite-07` received track receiving many disjoint `SUBSCRIBE_DROP` runs on both an expiring pool (asserting pool capacity holds immediately without waiting for the 15 s sweep and without evicting another broadcast's cached groups or held group head) and a capacity-bounded pool with `expiry: None`.

Public API: none. Wire: none.

## Closes

- [#10213](https://github.com/moq-dev/moq/issues/10213)

## Related

- [Prove lite-07 per-range subscription, drop, and reset accounting](/quest/m2/lite07-wire-invariants/range-accounting.md) - checks drop/range accounting before freeze
