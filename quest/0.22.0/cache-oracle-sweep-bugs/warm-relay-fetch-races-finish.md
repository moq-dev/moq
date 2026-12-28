# [M] Preserve warm-relay fetch of a held group when racing track finish

## Goal

Prevent a warm relay warmed by an earlier bounded-time read (`Time(700)..=Time(700)`)
from failing a `Fetch` of a held group with `NotFound` (`Rule::Owed`) when that
fetch races track `Finish`. Pin the shrunk reproducer script(s) from
[#14660](https://github.com/moq-dev/moq/issues/14660) under
`vectors/cache-oracle/cases/` with no `KNOWN` exemption, add focused
deterministic Rust (and JS, if mirrored) regressions, and sync `rs/moq-net` and
`js/net`.

Boundaries and non-goals:

- Never retry `NotFound` (or branch on error variants for recovery control flow):
  `AGENTS.md` requires treating errors as opaque failures. Fix the root cause
  that falsely produces `NotFound`.
- Do not weaken `Rule::Owed` or add a `KNOWN` exemption.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

### Reproduce, trace, and pin

Both shrunk scripts from [#14660](https://github.com/moq-dev/moq/issues/14660)
fail in two fresh processes on `main` (`a_racing_cache_stays_lawful`,
`MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000`):

1. FIFO (`KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0`), losing held group `175`:

```json
{"pace":{"Racing":{"secs":0,"nanos":35000000}},"relays":1,"latency":{"secs":0,"nanos":17000000},"max_age":null,"capacity":null,"twin":false,"history":false,"steps":[{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":700},"priority":0}}}},{"Update":{"read":0,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":700},"end":{"group":0,"past":700},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":1,"past":0},"priority":0}}}},"Finish"]}
```

2. Random (`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`), losing held group `185`:

```json
{"pace":{"Racing":{"secs":0,"nanos":37000000}},"relays":1,"latency":{"secs":0,"nanos":18000000},"max_age":null,"capacity":null,"twin":false,"history":false,"steps":[{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":700},"priority":0}}}},{"Update":{"read":0,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":700},"end":{"group":0,"past":700},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":1,"past":0},"priority":0}}}},"Finish"]}
```

Replay both scripts with wire/state tracing to pinpoint which exact path
produces `StreamError::NotFound` for the fetched group (`175` / `185`):

1. **`ServeLoop` -> `FinishedServe` handoff and dropped `SUBSCRIBE_UPDATE`**:
   Inspect `rs/moq-net/src/lite/subscriber/serve.rs:647-675` (`ServeEnd::Finished`
   calling `range_fills.finish_feed()`), `serve.rs:1240-1268` (`take_fill`
   routing `Fetch` into `range_fills` vs `fetches` based on `within_live`),
   `serve.rs:2115-2135` (`SUBSCRIBE_UPDATE` dropped once upstream stops reading
   after finishing), and `serve.rs:1865-1895, 2268-2315` (`poll_finishing` and
   `range_fills.poll`). Check whether a fill pushed to `range_fills` rides an
   ending subscription whose `SUBSCRIBE_UPDATE` is dropped or never acknowledged
   before `finish_feed()`, leaving the fill settled with `NotFound` instead of
   served by a fresh `Recovery` in `FinishedServe`.
2. **`record_start` -> `range_fills.skip` (`Refusal::Passing(StreamError::NotFound)`)**:
   Inspect `rs/moq-net/src/lite/subscriber/serve.rs:1548-1567` (`record_start`),
   `rs/moq-net/src/lite/subscriber/fills.rs:146-156, 378-385, 495-660, 1185-1315`
   (`RangeFills::refusal` mapping `self.skipped` to
   `Refusal::Passing(StreamError::NotFound)` and `Recovery`'s `Recv::Ended`
   prefix handling), and `rs/moq-net/src/lite/subscriber/subscribe.rs:319-332, 1066-1160`
   (`settle_unserved`, `begin_subscription`). Check whether `SUBSCRIBE_START 0`
   from the earlier `Time(700)..=Time(700)` read or an unserved/ended range
   answer causes `range_fills.skip` or `Recovery` to refuse group `175`/`185` as
   `NotFound`.
3. **Track-side `CachedFetch` racing `SUBSCRIBE_END` / `finish_at`**:
   Inspect `rs/moq-net/src/lite/subscriber/serve.rs:1626-1658`
   (`SubscribeResponse::End` calling `serving.finish_at`),
   `rs/moq-net/src/model/track/consumer.rs:2163-2258` (`CachedFetch::poll_answer`),
   and `rs/moq-net/src/model/track/state/readers.rs:586-619` (`poll_fetch_cached`).
   Check whether `finish_at`, `finish_shared`, or `result.outcome()` closing
   during the `ServeLoop` -> `FinishedServe` transition prematurely returns
   `NotFound` while the group is still held at the publisher.

### Fix across Rust and JS

- Fix the verified root cause cleanly at the state-machine boundary (never via
  retries or error-variant branching) so a fetch of a group below the track's
  declared end is always forwarded/recovered through `FinishedServe` (or an
  independent one-shot `SUBSCRIBE`) whenever the live feed finishes before
  serving it.
- Check JavaScript parity in `js/net/src/lite/subscriber.ts` and
  `js/net/src/lite/fills.ts` (since `js/net/src/cache-oracle.replay.test.ts` does
  not model relay chains). If the same `finish_feed` / `skipped` / `SUBSCRIBE_END`
  race exists in JS, fix it in the same PR and add a focused JS regression test.

### Guard and verify

- Pin the shrunk script(s) under `vectors/cache-oracle/cases/` (e.g.,
  `warm_relay_fetch_races_finish.json`, and the random-schedule timing variant
  if it exercises a distinct interleaving) with no `KNOWN` entry.
- Add a focused deterministic Rust test in
  `rs/moq-net/src/lite/subscriber/tests.rs` reproducing the exact `Fetch`-vs-
  `Finish` race after a bounded `Time` read without relying on random schedule
  luck.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    under both default FIFO and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (twice
    in fresh processes).
  - `MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000` on `a_racing_cache_stays_lawful`
    under both `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0` and
    `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`.
  - `just js fast net cache-oracle.replay`, focused Rust/JS tests,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Closes

- [#14660](https://github.com/moq-dev/moq/issues/14660)

## Related

- [#14659](https://github.com/moq-dev/moq/issues/14659) - separate warm-relay fetch `NotFound` for a producer-skipped open group
