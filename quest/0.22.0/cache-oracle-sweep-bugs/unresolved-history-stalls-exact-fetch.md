# [M] Stop an unresolved history range from stalling an exact fetch

## Goal

Prevent an unresolved history range (`6700`) on a downstream relay from
stalling an independent exact `Fetch` of a held group (`2000`) on a two-relay
warm path, while keeping the unresolved history range pending rather than
prematurely resolving or dropping it. Pin the shrunk script from
[#14417](https://github.com/moq-dev/moq/issues/14417) under
`vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`, and keep `@moq/net` in sync
via direct JS source inspection.

Boundaries and non-goals:

- No public API or wire-format changes (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Preserve the unresolved history range as pending rather than converting it to
  an empty result or dropping it; a genuinely absent group/range fetched on the
  same path must still return the protocol's correct end or error.
- Keep separate from [#14418](https://github.com/moq-dev/moq/issues/14418)
  ([warm-relay-aborted-successor-history](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md)),
  [#14200](https://github.com/moq-dev/moq/issues/14200) (expired finished-track
  fetch hang, fixed in [#14304](https://github.com/moq-dev/moq/pull/14304)),
  and [#14397](https://github.com/moq-dev/moq/issues/14397) (sparse-tail
  refusal).

## Plan

### Root-cause investigation (`origin/main`)

In [#14417](https://github.com/moq-dev/moq/issues/14417) (seed 42 FIFO cache
oracle sweep while checking [#14377](https://github.com/moq-dev/moq/pull/14377),
Quiet pace, 2 relays, unbounded cache, no publisher `max_age`, open track):

1. The publisher appends whole groups `0` and `2000`.
2. A live reader through relay 1 (`hop: 0`, behind 5 s, max age 5 s) warms
   relay 1 with groups `0` and `2000`.
3. The publisher appends whole group `6000`.
4. A live reader through relay 2 (`hop: 1`, latest + history at `6700`, max age
   1 s) receives group `6000` while its extra history range at `6700` (above
   the newest group `6000`) stays unresolved.
5. An exact `Fetch` at `hop: 1` for group `2000` (`Fetch { at: { group: 4,
   past: 0 } }`) at 10 s stalls on the warm two-relay path, receiving neither
   group `2000` nor an end (`Rule::Owed`). Direct and cold paths both return
   whole group `2000` and finish, so the replay also flags `Rule::Cached`.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/src/model/track/miss.rs:1389-1508` (`Misses::judge`) and
  `:3257-3336` (`fills_below`, `bounded_misses`, `awaited`): check whether the
  history range at `6700` leaves `state.data.upstream.start` in
  `FeedStart::Pending(_)` or changes `state.data.upstream.fed`. Inspect how
  `unresolved` (`:1418-1423`), `bounded_misses` (`:3277-3312`), and `awaited`
  (`:3316-3336`) classify group `2000` for an exact `Fetch`: verify whether
  `fed` or `unresolved` masks group `2000` out of the fetch's ask or defers it
  behind the unrelated `6700` history range.
- `rs/moq-net/src/model/track/fill.rs:2496-2500` (`TrackState::drop_unfed`)
  returns early whenever
  `matches!(self.data.upstream.start, FeedStart::Pending(_))`; verify how fill
  settlement and refusals behave while an unrelated history range keeps
  `upstream.start` pending.
- `rs/moq-net/src/model/track/subscriber.rs:740-785` (`Subscriber::owes`):
  verify whether the `upstream.start` / `asks` / `fills_below` logic holds back
  an exact fetch or reports group `2000` as owed/unasked while
  `FeedStart::Pending(_)` is caused by the unresolved `6700` history range.
- `rs/moq-net/src/lite/subscriber/subscribe.rs:200-226`
  (`SubStream::feed_start`) and `:375-481` (`withheld`, `fed`, `unplaced`,
  `delivers`): check what relay 2 computes for `feed_start()` and `fed()` when
  the live reader receives `6000`. Trace which ranges get the reported starts
  at `0` and `6001`, and distinguish a placed start from delivery of the
  pending history at `Time(6700)`.
- `rs/moq-net/src/lite/subscriber/fills.rs:430-751` (`RangeFills::poll`) and
  `rs/moq-net/src/lite/subscriber/serve.rs:1199-1219` (`ServeLoop::take_fill`),
  `:1378-1526` (`ServeLoop::begin`, `record_start`, `apply_starts`), and
  `:1787-1816` (`ServeLoop::poll` `set_fed_beside`): trace whether relay 2
  dispatches the exact fetch for group `2000` onto `range_fills` or a one-shot
  `FillServeRun`, and whether relay 1's `TrackRun` or relay 2's `ServeLoop`
  stalls that fill behind the unresolved `Time(6700)` range on the shared
  upstream subscription.

### Shrunk script to pin under `vectors/cache-oracle/cases/`

Pin the exact shrunk script from
[#14417](https://github.com/moq-dev/moq/issues/14417) under
`vectors/cache-oracle/cases/` with a descriptive name and no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`:

```json
{"pace":"Quiet","relays":2,"latency":{"secs":0,"nanos":0},"max_age":null,"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":5,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":5,"nanos":0},"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":1,"read":{"Live":{"behind":null,"history":{"group":11,"past":700},"tune":{"priority":0,"ascending":false,"max_age":{"secs":1,"nanos":0},"widen":false}}}}},{"Read":{"hop":1,"read":{"Fetch":{"at":{"group":4,"past":0},"priority":0}}}}]}
```

### Rust and JavaScript parity

Adding the vector under `vectors/cache-oracle/cases/` automatically runs it in
`js/net/src/cache-oracle.replay.test.ts`, but that viewer-side replay replaces
the relay chain with one publisher over one or two links (`:1-2`, omitting
`relays` and `capacity`). Passing the JS replay alone therefore does not prove
`@moq/net` is unaffected. Inspect the mirrored JS sources directly before
concluding JS is unaffected:

- `js/net/src/track.ts`: `#boundedMisses` (`:3978-4000`), `#feedStart` /
  `#vouchedFeed` / `#fillFloor` (`:5128-5170`), and `#askFills` wire-fetch
  accounting (`:7684-7725`).
- `js/net/src/lite/subscriber.ts`: `#declareFeed` (`:3746-3812`, including
  `timeFloors` and `feed` construction when an unanswered `Time` range sits
  beside an answered live range) and `js/net/src/lite/fills.ts`.

If `@moq/net` shares the bug, fix both Rust and JS in the same PR per
`AGENTS.md`, add a focused JS regression test, and run
`just test interop --all`.

### Verification

- Confirm the pinned vector fails with `Rule::Owed` on the final warm read
  before the fix and passes twice in fresh processes after the fix via
  `found_bugs_stay_fixed`:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused deterministic Rust regression tests (both model/memory and
  two-relay wire transport) proving:
  1. An exact `Fetch` of held group `2000` at relay 2 delivers group `2000` and
     finishes while the unresolved `6700` history range remains pending (not
     prematurely resolved to empty or dropped).
  2. A genuinely absent group/range fetched under the same conditions still
     returns the protocol's correct end/error without stalling or fabricating
     content.
- Re-run the seed 42 sweep under both FIFO and random/probe schedules:
  - `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250 just test cache-oracle`
  - `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250 just test cache-oracle`
- Run `just js fast net cache-oracle.replay`, the resumed reader checks in
  `rs/moq-net/verify/README.md`, `just ci`, and
  `just api-diff --deny --changed=origin/main` (plus `just test interop --all`
  if JS changes).

Public API: none. Wire: none.

## Closes

- [#14417](https://github.com/moq-dev/moq/issues/14417)

## Related

- [#14198](https://github.com/moq-dev/moq/issues/14198) - earlier unplaced-read stall class
- [#14200](https://github.com/moq-dev/moq/issues/14200) - distinct expired finished-track fetch hang (fixed in [#14304](https://github.com/moq-dev/moq/pull/14304))
- [#14377](https://github.com/moq-dev/moq/pull/14377) - completeness oracle PR where seed 42 exposed this bug
- [/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md) - distinct aborted-successor start-placement bug ([#14418](https://github.com/moq-dev/moq/issues/14418))
