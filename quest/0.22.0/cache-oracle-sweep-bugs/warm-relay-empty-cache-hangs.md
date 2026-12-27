# [M] Fix warm-relay empty-cache and finished-track hangs

## Goal

Fix warm-relay hangs and empty answers in sub-cases 1–3 of
[#14365](https://github.com/moq-dev/moq/issues/14365):

1. Verify sub-case 1 (`max_age = 0` fetch of a finished track hanging with
   `Lost`/`Waiting`) against landed [#14304](https://github.com/moq-dev/moq/pull/14304),
   fix any remaining failure if it still reproduces, and pin its vector.
2. Fix sub-case 2 so a live join at a warm relay that learned a track's end via
   an earlier time lookup while holding no groups asks upstream or settles
   instead of hanging (`Owed`, `Waiting`).
3. Fix sub-case 3 so an `Oldest` read at a `capacity = 0` warm relay delivers
   the owed groups instead of returning nothing (`Owed`) under random/probe
   scheduling.

Pin all three shrunk scripts as independent JSON files under
`vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: sub-case 4 (lost wakeup in `lite/publisher/run.rs`)
lives in
[/quest/0.22.0/cache-oracle-sweep-bugs/publisher-run-lost-wakeup.md](/quest/0.22.0/cache-oracle-sweep-bugs/publisher-run-lost-wakeup.md),
and the epic README closes [#14365](https://github.com/moq-dev/moq/issues/14365)
once all four vectors pass together. No public API or wire-format changes
(`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes).

## Plan

### Sub-case 1: `max_age = 0` fetch of a finished track (`Lost`, `Waiting`)

Sub-case 1 overlaps open PR [#14304](https://github.com/moq-dev/moq/pull/14304)
(`TrackWeak::answers` at `rs/moq-net/src/model/track/producer.rs:2835-2855`,
`TrackState::holds_read`, `TrackState::lapsed` / `unfed_expired`, and the
mirror in `js/net/src/track.ts:5431-5480`). This quest waits on
[/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md)
so you verify sub-case 1 directly against the landed [#14304](https://github.com/moq-dev/moq/pull/14304)
code first:

- Do not assume [#14304](https://github.com/moq-dev/moq/pull/14304) clears it
  without running it: pin sub-case 1's vector under
  `vectors/cache-oracle/cases/` and run `found_bugs_stay_fixed` and
  `js/net/src/cache-oracle.replay.test.ts` on it.
- If sub-case 1 still fails after [#14304](https://github.com/moq-dev/moq/pull/14304)
  lands, fix the remaining gap (in both Rust and JS if mirrored) in this PR.

Script for sub-case 1:

```json
{"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":0,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},"Finish",{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":7,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":1,"past":0},"priority":0}}}}]}
```

### Sub-case 2: live join hangs on finished empty warm copy (`Owed`, `Waiting`)

An earlier time lookup (`Range { start: 0+5, end: 0+5 }`) told the warm relay
the track's end while holding no groups; a subsequent `Live` join waits for
upstream to place it, and the relay never subscribes or probes to ask.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/src/lite/subscriber/serve.rs:26-225` (`FinishedServe` and
  `FinishedServe::probe`, entered from `TrackServeRun::poll_run` at `:615-635`):
  check how a live join arriving after the track entered `FinishedServe` (with
  no groups cached) asks upstream for its tail/placement.
- `rs/moq-net/src/model/track/state/lifecycle.rs:345-410`
  (`TrackState::awaits_time_answer`, `tail_asks_of`, `probes_ended`,
  `unknown_tail`, `tail_asks`, `answer_tail`): check why a live join on a
  completed empty copy stays parked waiting on upstream placement when no probe
  or subscription is issued.
- `rs/moq-net/src/lite/subscriber/serve.rs:1375-1415` (`ServeLoop::begin`) and
  `rs/moq-net/src/model/track/producer.rs:2835-2865` (`TrackWeak::answers`):
  check whether the empty finished copy should instead stop answering live joins
  or issue a tail probe / upstream request so the join resolves and ends cleanly.

Script for sub-case 2:

```json
{"pace":{"Racing":{"secs":0,"nanos":21000000}},"relays":1,"latency":{"secs":0,"nanos":10000000},"max_age":null,"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},"Finish",{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":5},"end":{"group":0,"past":5},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":5},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}}]}
```

### Sub-case 3: `Oldest` read gets nothing at `capacity = 0` warm relay (`Owed`)

Reproduces under `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random
KIO_SIM_PROBE=1` (3 relays, `capacity = 0`, two `Range { start: None, end: 0 }`
reads after a time range); the default FIFO schedule passes.

Inspect:

- `rs/moq-net/src/lite/subscriber/serve.rs:1375-1520` (`ServeLoop::begin`,
  `record_start`, `apply_starts`) and `rs/moq-net/src/model/track/state/readers.rs:107-115`
  (`TrackState::reached`): check how an `Oldest` bounded read interacts with a
  warm relay whose cache evicted everything at `capacity = 0` (e.g., whether
  the relay treats the range as already reached/answered or misses requesting
  upstream when groups were evicted under zero capacity).
- `rs/moq-net/src/lite/publisher/run.rs:120-180` (`Unstarted::start`) and
  `rs/moq-net/src/model/track/miss.rs`: check whether an `Oldest` start placed
  or filled at `capacity = 0` drops the owed group before the downstream reader
  observes it.

Script for sub-case 3:

```json
{"pace":{"Racing":{"secs":0,"nanos":9000000}},"relays":3,"latency":{"secs":0,"nanos":6000000},"max_age":null,"capacity":0,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":700},"end":{"group":0,"past":700},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":1,"read":{"Range":{"start":null,"end":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Insert":{"at":0,"end":"Whole"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Dropped"}},{"Insert":{"at":0,"end":"Whole"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}}]}
```

### Rust and JavaScript parity

`js/net/src/cache-oracle.replay.test.ts:1-2` replaces the relay chain with one
publisher over one or two links (omitting `relays` and `capacity`), so passing
the JS replay alone does not exercise warm-relay empty-cache or `capacity = 0`
paths. Inspect `js/net/src/track.ts`, `js/net/src/lite/subscriber.ts`, and
`js/net/src/lite/publisher.ts` directly for each of sub-cases 1–3 (and add a
focused JS test where the logic is mirrored) before concluding JS is
unaffected. Sync any mirrored logic in `js/net` in the same PR per `AGENTS.md`
(and run `just test interop --all` when JS changes).

### Verification

- Update `found_bugs_stay_fixed` in
  `rs/moq-net/tests/integration/cache_oracle/mod.rs:241-256` (if not already
  updated by a sibling quest) so it passes `env("KIO_SIM_SEED", SEED)` instead
  of hardcoding `SEED` (and treats a set `KIO_SIM_SEED` as non-default so
  FIFO/seed-6 `KNOWN` expectations stay scoped to default runs). Otherwise
  `Replay::run` overwrites `KIO_SIM_SEED` with `6` and never exercises sub-case
  3's seed `1759502628`.
- Pin all three scripts as separate files under `vectors/cache-oracle/cases/`
  with no `KNOWN` entry.
- Confirm sub-cases 2 and 3 (and sub-case 1 if still broken after #14304) fail
  before the fix and all three pass after the fix under both default and
  random/probe schedules:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  - `KIO_SIM_SEED=1759502628 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused deterministic unit/model tests that run in normal `just ci`
  asserting that the upstream probe/subscription or fetch is issued and reaches
  a finite terminal outcome for each fixed case (especially sub-case 3, since
  CI runs `found_bugs_stay_fixed` only under default FIFO/seed-6 where sub-case
  3 already passes).
- Run `just js fast net cache-oracle.replay`, the resumed reader checks in
  `rs/moq-net/verify/README.md`, `just ci`, and
  `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md](/quest/0.22.0/cache-oracle-bugs/warm-relay-max-age.md) - sub-case 1 overlaps PR #14304 (`TrackWeak::answers`, `TrackState::lapsed`); verify against it once landed

## Related

- [#14365](https://github.com/moq-dev/moq/issues/14365) - sub-cases 1–3 (closed by epic README once all four vectors pass)
- [#14304](https://github.com/moq-dev/moq/pull/14304) - open max-age fix overlapping sub-case 1
- [/quest/0.22.0/cache-oracle-sweep-bugs/publisher-run-lost-wakeup.md](/quest/0.22.0/cache-oracle-sweep-bugs/publisher-run-lost-wakeup.md) - sub-case 4 of [#14365](https://github.com/moq-dev/moq/issues/14365)
