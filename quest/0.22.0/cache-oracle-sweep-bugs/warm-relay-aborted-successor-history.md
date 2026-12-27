# [M] Preserve warm-relay group 0 history delivery after an aborted successor

## Goal

A warm relay holding group `0` still sends a `SUBSCRIBE_START` and delivers
group `0` to a live-with-history read (from time `0` with a 1 s live budget)
after a newer group (`2000`) starts and aborts. Pin the shrunk script from
[#14418](https://github.com/moq-dev/moq/issues/14418) under
`vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`, add a focused
counterexample proving a genuinely absent group `0` never fabricates a start or
turns an aborted group into a delivered group, and keep `@moq/net` in sync via
direct JS source inspection.

Boundaries and non-goals:

- No public API or wire-format changes (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Keep separate from
  [#14417](https://github.com/moq-dev/moq/issues/14417)
  ([unresolved-history-stalls-exact-fetch](/quest/0.22.0/cache-oracle-sweep-bugs/unresolved-history-stalls-exact-fetch.md))
  and [#14329](https://github.com/moq-dev/moq/issues/14329)
  ([warm-relay-live-loses-held-group](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-live-loses-held-group.md))
  so a generalized cache change does not erase one owed-range class while
  fixing another.

## Plan

### Relationship to `#14377` and `#14336`

- [#14377](https://github.com/moq-dev/moq/pull/14377) added the per-range
  completeness check that surfaces `Rule::Owed` on the final warm read.
- Check first whether [#14336](https://github.com/moq-dev/moq/pull/14336)
  ([/quest/0.22.0/cache-oracle-bugs/start-placement.md](/quest/0.22.0/cache-oracle-bugs/start-placement.md))
  resolves this failure once landed. Even if `#14336` fixes the underlying
  warm-relay start placement, still pin the shrunk `#14418` vector under
  `vectors/cache-oracle/cases/` with no `KNOWN` entry, add the focused
  regression and absent-group-0 counterexample, and verify `@moq/net` parity.

### Root-cause investigation (`origin/main`)

In [#14418](https://github.com/moq-dev/moq/issues/14418) (seed 6 FIFO cache
oracle sweep, Quiet pace, 1 relay, unbounded cache, no publisher `max_age`),
the publisher writes group `0` whole, starts group `2000` open and aborts it
(`End { group: 0, end: "Aborted" }`), then a bounded read `[null, 0]` warms the
relay with group `0`. When a subsequent `Live { behind: 0s, history: Time(0),
max_age: 1s }` read joins the warm relay, upstream explicitly places both
starts at `0` and group `0` reached the relay (at 6 s and again at 8 s), yet
the warm relay never sends the viewer a `SUBSCRIBE_START` and delivers nothing
(`Rule::Owed`), whereas direct and cold paths both return group `0`.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/src/model/track/state/lifecycle.rs:425-430`
  (`TrackState::serves_bounded`) and
  `rs/moq-net/src/model/track/state/readers.rs:290-292` (`TrackState::readable`):
  a live-with-history read has an open window (`window.end().is_none()`), so
  `serves_bounded` falls back to `readable()` rather than serving held cache
  entries directly; verify whether the aborted successor (`2000`) or prior
  bounded read leaves the warm copy unreadable or misstates its live edge.
- `rs/moq-net/src/model/track/subscriber.rs:480-505`
  (`Subscriber::poll_group_in` `parked` fast path) and `:1670-1707`
  (`Subscriber::poll_start_from`): check whether an aborted successor leaves
  the relay's cursor parked or `poll_start_from` returning `Pending` (waiting
  on `Consumer::poll_state_start` or `window.is_waiting_above(floor) ||
  window.is_reaching()`), preventing the relay's publisher loop from resolving
  delivery.
- `rs/moq-net/src/model/track/miss.rs:1389-1508` (`Misses::judge`): check how
  `FeedStart::Pending(_)` (`:1418-1423`), `newest_produced`, and `unresolved`
  treat group `0` once successor `2000` aborts.
- `rs/moq-net/src/lite/subscriber/subscribe.rs:200-276`
  (`SubStream::feed_start`, `report_starts`) and `:375-481` (`withheld`, `fed`,
  `unplaced`, `delivers`), together with
  `rs/moq-net/src/lite/subscriber/serve.rs:1426-1526` (`ServeLoop::record_start`,
  `apply_starts`): verify whether upstream's explicit start-`0` answers for the
  live join and history range propagate into the warm copy's `time_starts`,
  `oldest`, `latest`, and `feed_start` without letting the aborted successor or
  the live join's 1 s budget clear the independent history obligation.
- `rs/moq-net/src/lite/publisher/run.rs:1093-1180` (`TrackRun::report_started`),
  `:1366-1436` (`TrackRun::poll_track` `unresolved` resolution via `poll_start`
  / `places_any`), and `:2162-2260` (`starts`, `per_range`, `placer`,
  `places_any`, `largest`): verify why the warm relay's `TrackRun` serving the
  viewer never emits `SUBSCRIBE_START` even though group `0` is held whole and
  upstream answered both starts at `0`.

### Missing-group counterexample

Add a focused counterexample test where group `0` genuinely never arrived (for
example, only an aborted successor exists or group `0` is absent/dropped).
Verify the fix never fabricates a `SUBSCRIBE_START` for group `0` and never
turns an aborted group into a delivered group.

### Shrunk script to pin under `vectors/cache-oracle/cases/`

Pin the exact shrunk script from
[#14418](https://github.com/moq-dev/moq/issues/14418) under
`vectors/cache-oracle/cases/` with a descriptive name and no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`:

```json
{"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":null,"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},{"End":{"group":0,"end":"Aborted"}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":{"secs":1,"nanos":0},"widen":false}}}}}]}
```

### Rust and JavaScript parity

Adding the vector under `vectors/cache-oracle/cases/` automatically runs it in
`js/net/src/cache-oracle.replay.test.ts`, but that viewer-side replay replaces
the relay chain with one publisher over one or two links (`:1-2`, omitting
`relays` and `capacity`). Passing the JS replay alone therefore does not prove
`@moq/net` is unaffected. Inspect the mirrored JS sources directly before
concluding JS is unaffected:

- `js/net/src/track.ts`: `#feedStart` (`:5128-5139`), `#vouchedFeed`
  (`:5144-5148`), `#fillFloor` (`:5155-5170`), and time/live start placement.
- `js/net/src/lite/subscriber.ts`: `#reportStarts` (`:3709-3739`) and
  `#declareFeed` (`:3746-3812`).
- `js/net/src/lite/publisher.ts`: unresolved/start resolution (`:2993-3108`).

If `@moq/net` shares the bug, fix both Rust and JS in the same PR per
`AGENTS.md`, add a focused JS regression test (including the absent-group-0
counterexample), and run `just test interop --all`.

### Verification

- Confirm the pinned vector reproduces `Rule::Owed` on the final warm read
  before the fix (unless already resolved by landed `#14336`) and passes twice
  in fresh processes after the fix via `found_bugs_stay_fixed`:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused deterministic Rust regression tests covering:
  1. Warm relay retaining and re-advertising group `0` (emitting
     `SUBSCRIBE_START` and delivering group `0`) for a live-with-history join
     with a 1 s live budget after successor group `2000` aborts.
  2. Counterexample where group `0` genuinely never arrived, proving no start
     is fabricated and an aborted group is never delivered.
- Re-run the seed 6 sweep under both FIFO and random/probe schedules:
  - `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 MOQ_CACHE_SEED=6 MOQ_CACHE_CASES=250 just test cache-oracle`
  - `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=6 MOQ_CACHE_CASES=250 just test cache-oracle`
- Run `just js fast net cache-oracle.replay`, the resumed reader checks in
  `rs/moq-net/verify/README.md`, `just ci`, and
  `just api-diff --deny --changed=origin/main` (plus `just test interop --all`
  if JS changes).

Public API: none. Wire: none.

## Closes

- [#14418](https://github.com/moq-dev/moq/issues/14418)

## Related

- [#14336](https://github.com/moq-dev/moq/pull/14336) - start-placement PR (`/quest/0.22.0/cache-oracle-bugs/start-placement.md`); verify whether landing it resolves this case
- [#14377](https://github.com/moq-dev/moq/pull/14377) - completeness oracle PR where seed 6 exposed this bug
- [/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-live-loses-held-group.md](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-live-loses-held-group.md) - related warm-relay live-read loss ([#14329](https://github.com/moq-dev/moq/issues/14329))
- [/quest/0.22.0/cache-oracle-sweep-bugs/unresolved-history-stalls-exact-fetch.md](/quest/0.22.0/cache-oracle-sweep-bugs/unresolved-history-stalls-exact-fetch.md) - distinct two-relay fetch stall ([#14417](https://github.com/moq-dev/moq/issues/14417))
