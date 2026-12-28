# [S] Wake parked expiry readers when eviction forgets a shadowed departure

## Goal

When cache eviction removes a group and `TrackState::forget_departed_above` drops
a shadowed departure record in `eviction.departed`, wake every expiry reader
parked on `expiry::Wakes` whose successor deadline could move forward, and keep
superseded deadlines sound across both `rs/moq-net` and `js/net`. Fix the
`front_untells_copy` lost wakeup on `KIO_SIM_SEED=1759502628` under
`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (and nightly `test/cache-oracle.sh`),
add focused deterministic Rust and JS regressions that run in `just ci`, and
keep `KNOWN` empty.

Boundaries and non-goals:

- Preserve the O(affected) wake discipline in `rs/moq-net/src/model/expiry.rs`;
  never call `wake_all()` on group eviction or departure forgetting.
- Do not add a `KNOWN` exemption or relax `front_untells_copy` / `KIO_SIM_PROBE`.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

### Reproduce

`vectors/cache-oracle/cases/front_untells_copy.json` is already pinned. Verify
the failure in two fresh processes on `main`:

```sh
KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 \
  just rs test -P sweep --success-output final -p moq-net --release --features async --test integration \
  -E 'test(=cache_oracle::found_bugs_stay_fixed)'
```

### Root cause and fix across Rust and JS

Verified mechanism on `main`:

1. A parked `GroupServe::poll_closing` (`rs/moq-net/src/lite/publisher/serve_group.rs:995-1035`)
   polls `group.poll_expired(waiter)` (`rs/moq-net/src/model/track/expiry.rs:212-251`)
   for group `72` under a `200 ms` `max_age`. While the cache holds groups `72`
   and `162` and remembers evicted group `90` in `eviction.departed`
   (`arrived = 2.381 s`), `poll_drift` (`rs/moq-net/src/model/track/state/expiry.rs:1088-1126`)
   short-circuits `gone.map(|(_, gone)| gone.arrived).or_else(|| self.superseded_at(arrival, servable, superseded))`,
   parking on `2.581 s` without recording `90` in `Superseded`.
2. Evicting group `72` runs `TrackState::remove_slot`
   (`rs/moq-net/src/model/track/state/shedding.rs:156-189`), which calls
   `TrackState::forget_departed_above`
   (`rs/moq-net/src/model/track/state/expiry.rs:245-259`). Because group `18`'s
   lower departure now shadows `90`, `forget_departed_above` removes `90` from
   `eviction.departed` and calls only `self.cache.record_change(shadowed)`
   (waking `watch_changes`), never `self.cache.wakes()`.
3. Judged again, `72`'s successor falls through to cached group `162`
   (`arrived = 2.186 s`, deadline `2.386 s`, already past), so `72` is stale
   immediately, yet the parked publisher is never woken until its old `2.581 s`
   wall deadline (`195 ms` late, tripping `KIO_SIM_PROBE=1` `lost wakeup`).

Settled approach (prefer targeted expiry wakeups over `Superseded`-only):

- Do not rely on `Superseded`-only recording as the sole fix: several expiry
  callers pass `superseded = None` (including `poll_head_stale`
  (`rs/moq-net/src/model/track/state/expiry.rs:807-821`), `poll_stale`'s
  `max_age_past` pass (`expiry.rs:1048-1065`), and `CachedFetch::poll_answer`),
  so they still rely on `eviction.departed` and `expiry::Wakes`.
- In `TrackState::forget_departed_above`
  (`rs/moq-net/src/model/track/state/expiry.rs:245-259`), wake parked expiry
  readers whose successor could have been `shadowed` via `expiry::Wakes`
  (`rs/moq-net/src/model/expiry.rs:243-256, 299-319`). Note that
  `watch_landing(key, waiter)` registers under `parked.landings` and
  `watch_held(key, waiter)` under `parked.held`, and `landed(below, shadowed)`
  already wakes every parked landing/held reader in `[below.unwrap_or(0), shadowed)`
  (and `held` at `shadowed`) in O(affected) time without `wake_all()`. Compute
  `below` as the nearest lower cached or departed boundary beneath `key` (or
  `remove_slot`'s lower cached neighbor) so every reader parked on a key in
  `[below, shadowed)` (including an evicted `key` like `72` whose `GroupServe`
  is parked via `FetchExpiry::watch_landing` (`rs/moq-net/src/model/track/expiry.rs:212-215`))
  is woken when `shadowed` is removed.
- Audit `poll_drift` and `superseded_at`
  (`rs/moq-net/src/model/track/state/expiry.rs:614-637, 1088-1126`) as well:
  verify whether `Superseded` should also record departed successors or stay
  keyed to `arrival`, and verify there are no other sites where removing a
  departure or stamp shifts a wall/media deadline without waking `expiry::Wakes`
  (check `trim_stamps` in `expiry.rs:220-243` and `remove_slot` in
  `shedding.rs:156-189`).
- Sync JavaScript parity in `js/net/src/track.ts:4325-4416, 6558-6566, 6707-6732`
  (`#uncache`, `#depart`, `#forgetDepartedAbove`, `#clockedAt`, `#supersededAt`):
  verify whether `#forgetDepartedAbove` bumps the timeline/expiry signal watched
  by parked expiry readers (see `js/net/src/parked-expiry.test.ts`), and if not,
  wake the same affected expiry watchers in `#forgetDepartedAbove`.
- When opening the fix PR, verify `quest pr caused-by` via git blame on
  `forget_departed_above` (note PR [#14463](https://github.com/moq-dev/moq/pull/14463)
  fixed a sibling post-eviction wakeup loss and PR
  [#14647](https://github.com/moq-dev/moq/pull/14647) added seed `1759502628` to
  nightly; neither necessarily introduced the omission).

### Guard and verify

- Add a focused deterministic Rust unit test in
  `rs/moq-net/src/model/expiry/test.rs` (and/or `model/track/test/`) reproducing
  the exact 4-group layout: cache holds `72` and `162` (with `162` arrived
  earlier than evicted `90`), `18` and `90` departed, a parked `GroupServe`/
  `poll_expired` (plus a `poll_head_stale` caller with `superseded = None`)
  sleeps on `90`'s deadline, evicting `72` forgets `90` and immediately wakes
  the waiter so `poll_expired` observes `162`'s earlier deadline.
- Add the matching deterministic JS test in `js/net/src/parked-expiry.test.ts`.
- Verify:
  - `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -P sweep --success-output final -p moq-net --release --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    (twice in fresh processes).
  - Default-schedule `found_bugs_stay_fixed` and `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`.
  - `just js fast net parked-expiry`, `just js fast net cache-oracle.replay`,
    `just check`, and `just api-diff --deny --changed=origin/main`.

## Closes

- [#14658](https://github.com/moq-dev/moq/issues/14658)

## Related

- [#14463](https://github.com/moq-dev/moq/pull/14463) - sibling post-eviction wakeup fix for parked publishers
- [#14647](https://github.com/moq-dev/moq/pull/14647) - nightly sweep addition that surfaced seed `1759502628`
