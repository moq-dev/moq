# [M] Fix bounded Oldest-range hangs at zero-capacity warm relays

## Goal

Fix bounded `Oldest..=end` reads (`start: null, end: ...`) hanging without
receiving their owed groups (`Rule::Owed`) at warm relays with zero cache
capacity (`capacity: 0`) across both single-hop and multi-hop relay chains,
covering both shrunk scripts in
[#14661](https://github.com/moq-dev/moq/issues/14661) that remain after
[#14499](https://github.com/moq-dev/moq/pull/14499) and
[#14572](https://github.com/moq-dev/moq/pull/14572). Pin both scripts under
`vectors/cache-oracle/cases/` with no `KNOWN` exemption, add focused
deterministic Rust (and JS, if mirrored) regressions, and sync `rs/moq-net` and
`js/net`.

Boundaries and non-goals:

- Do not close [#14661](https://github.com/moq-dev/moq/issues/14661) as a
  duplicate of [#14365](https://github.com/moq-dev/moq/issues/14365): PRs
  [#14499](https://github.com/moq-dev/moq/pull/14499) and
  [#14572](https://github.com/moq-dev/moq/pull/14572) are already landed on
  `main` and neither resolves these two scripts.
- Do not weaken `Rule::Owed`, add a `KNOWN` entry, or bypass `capacity: 0`
  eviction limits.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

### Reproduce, trace both scripts, and check for a shared cause

Both shrunk scripts from [#14661](https://github.com/moq-dev/moq/issues/14661)
fail under `a_racing_cache_stays_lawful` with `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0`
in two fresh processes on `main`:

1. `MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250`: through two relays (`relays: 3`,
   reading at `hop: 1`), ascending `Oldest..=10` receives group `5` but hangs
   before ever receiving group `10`:

```json
{"pace":{"Racing":{"secs":0,"nanos":5000000}},"relays":3,"latency":{"secs":0,"nanos":0},"max_age":null,"capacity":0,"twin":false,"history":false,"steps":[{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Dropped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":1,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":1,"read":{"Range":{"start":null,"end":{"group":0,"past":5},"tune":{"priority":0,"ascending":true,"max_age":null,"widen":false}}}}}]}
```

2. `MOQ_CACHE_SEED=206 MOQ_CACHE_CASES=1000`: through one relay (`relays: 1`),
   descending `Oldest..=2` receives nothing at all after `Evict` + `Insert` +
   `Fetch` + `Live`:

```json
{"pace":{"Racing":{"secs":0,"nanos":5000000}},"relays":1,"latency":{"secs":0,"nanos":6000000},"max_age":null,"capacity":0,"twin":false,"history":false,"steps":[{"Update":{"read":0,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Dropped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Dropped"}},{"Write":{"group":0,"size":16}},{"Insert":{"at":1,"end":"Whole"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":-1,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Write":{"group":0,"size":16}},{"Evict":{"hop":0}},{"Write":{"group":0,"size":16}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":0,"nanos":40000000},"widen":false}}}}},{"Insert":{"at":0,"end":"Whole"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":1,"past":0},"priority":0}}}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}}]}
```

Trace both scripts first to determine whether they share one root cause (fix
together in this PR) or stem from two independent state-machine bugs (if
independent and too broad for one clean fix, fix one in this PR and file/split
the second cleanly; do not close `#14661` until both pass).

Key code surfaces to inspect during tracing:

- **Miss judging and bounded reach at `capacity: 0`**:
  - `rs/moq-net/src/model/track/miss.rs:1465-1598` (`Misses::judge`),
    `miss.rs:3355-3460` (`bounded_misses`, `awaited`, `feed_dropped`): check why
    a bounded `Oldest..=end` read stops asking for group `10` (seed `42`) or any
    group in `Oldest..=2` (seed `206`) once `capacity: 0` evicts landed groups
    or `awaited` / `reached_end` / `Fed::Groups` masks them.
- **Oldest anchor resolution and window floor**:
  - `rs/moq-net/src/model/track/slot.rs:448-462` (`Holdings::reach` returning
    `Reach::Upstream`, `Reach::Unknown`, or `Reach::Held`).
  - `rs/moq-net/src/model/subscription/window.rs:1705-1735` (`Span::look_up`,
    `pass_pause`, `named`/`unnamed` span tracking).
  - `rs/moq-net/src/model/track/state/readers.rs:10-45` (`awaits_oldest`,
    `awaits_latest`, `knows_edge`), `240-265` (`reached_end`, `whole_group`),
    `345-380` (`readable`, `latest_live`, `first_live`).
- **Fill recovery and zero-capacity lapse/eviction accounting**:
  - `rs/moq-net/src/lite/subscriber/fills.rs:391-440, 480-660`
    (`refuse_unholdable`, `lapse`, `RangeFills::poll`): verify whether a group
    landed on a zero-capacity relay, evicted immediately, and then got neither
    re-asked nor recovered for the bounded `Oldest..=end` reader (or stalled on
    pacing / `recovered` / `unfit`).

### Fix across Rust and JS

- Apply the root-cause fix in `rs/moq-net` so bounded `Oldest..=end` reads make
  forward progress and deliver every owed group through single- and multi-hop
  zero-capacity warm relays without looping or hanging.
- Inspect the mirrored JS implementation in `js/net/src/track.ts`,
  `js/net/src/window.ts`, and `js/net/src/lite/fills.ts` (note that
  `js/net/src/cache-oracle.replay.test.ts` omits `relays` and `capacity`), and
  sync any mirrored bug in the same PR with focused JS unit tests.

### Guard and verify

- Pin both shrunk scripts under `vectors/cache-oracle/cases/` (e.g.,
  `zero_capacity_oldest_range_multihop.json` and
  `zero_capacity_oldest_range_descending.json`) with no `KNOWN` entry.
- Add focused deterministic Rust tests in
  `rs/moq-net/src/model/track/test/unheld.rs` and/or
  `rs/moq-net/tests/integration/sealed_copy_tail.rs` covering both zero-capacity
  `Oldest..=end` failure modes.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    under both default FIFO and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (twice
    in fresh processes).
  - `MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250` and
    `MOQ_CACHE_SEED=206 MOQ_CACHE_CASES=1000` on `a_racing_cache_stays_lawful`
    under `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0`.
  - `just js fast net cache-oracle.replay`, focused Rust/JS tests,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Closes

- [#14661](https://github.com/moq-dev/moq/issues/14661)

## Related

- [#14365](https://github.com/moq-dev/moq/issues/14365) - earlier `capacity: 0` `Oldest` range hang fixed by [#14499](https://github.com/moq-dev/moq/pull/14499)
- [#14507](https://github.com/moq-dev/moq/issues/14507) - follow-up zero-capacity `NotFound` bug fixed by [#14572](https://github.com/moq-dev/moq/pull/14572)
