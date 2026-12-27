# [M] Fix full-cache relay poll livelock

## Goal

A relay with a full cache (`capacity = 200_000` with 40 kB frames) makes
bounded progress without spinning polls at zero elapsed simulated time. The
reproducing script from [#14330](https://github.com/moq-dev/moq/issues/14330)
terminates cleanly and passes under `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random
KIO_SIM_PROBE=1`, and its (minimized if practical) vector is pinned under
`vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: fix the root cause of the self-rearming or eviction/
refetch cycle; never add poll caps, arbitrary iteration limits, or sleeps. No
public API or wire-format changes (`phase = "additive"`,
`just api-diff --deny --changed=origin/main` passes).

## Plan

### Root-cause investigation (`origin/main`)

[#14330](https://github.com/moq-dev/moq/issues/14330) reproduces on `main` in
`a_racing_cache_stays_lawful` under
`MOQ_CACHE_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (which passes
`206` as the simulator's `KIO_SIM_SEED` in `sweep`): the simulator halts after
polling 32,768 times with zero simulated time passing. In production this burns
a CPU core and violates `AGENTS.md`'s bounded-work invariant.

Inspect the interacting cache-pressure and serve-loop paths on `origin/main`:

- `rs/moq-net/src/model/cache.rs:190-255` (pool counters `used`, `pinned`,
  `floating`, `fill_held`, `recorded`, `charge_wake`) and `:692-785`
  (`Pool::poll`, `advance`, `release_due` immediate re-arm/wakeup paths).
- `rs/moq-net/src/model/track/state/shedding.rs:51-95` (`evict_for_debt`,
  `lose`, `evict_group`, `let_go`, `fills.unfit`) and `:350-480`
  (`pay_debt_tallied`): check whether a full cache repeatedly evicts a group
  whose fill/reader immediately re-requests it (or whether `hold_room`/`unfit`
  fails to break a fill-evict-retry loop under `capacity = 200_000` with 40 kB
  frames).
- `rs/moq-net/src/lite/subscriber/serve.rs:2250-2380` (and the surrounding
  `ServeLoop::poll` loop at `:2050-2249`): check whether `repoll`, `burst`,
  `range_fills`, `draining`, `fetches`, or `budget.poll_yield` re-enters the
  loop without yielding to time or waiting for an external event when pressure
  cannot be satisfied.

Note: `Step::Drain` in the script below does nothing when `twin` is `false`
(`rs/moq-net/tests/integration/cache_oracle/world.rs:391-396`) aside from
adding one 1 ms racing pace gap, so do not chase route-drain/GOAWAY
interactions unless minimizing shows that the extra gap affects timing.

Trace which task(s) are repeatedly woken and polled at the stuck simulated
instant under seed `206` (`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`), and
eliminate the non-terminating cycle at its source (for example, preventing a
group that cannot fit from immediately re-triggering an identical fill/eviction
or preventing a zero-progress self-wake).

### Reproducing script to pin under `vectors/cache-oracle/cases/`

Reproduce with the script from [#14330](https://github.com/moq-dev/moq/issues/14330)
(shrink further, dropping `Drain` if its extra 1 ms pace gap is unnecessary, as
long as it still reproduces deterministically under seed `206`,
`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`) and pin it under
`vectors/cache-oracle/cases/` with no `KNOWN` entry:

```json
{"pace":{"Racing":{"secs":0,"nanos":1000000}},"relays":1,"latency":{"secs":0,"nanos":0},"max_age":null,"capacity":200000,"twin":false,"history":false,"steps":[{"Append":{"frames":2,"size":40000,"end":"Open","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":1,"past":0},"priority":0}}}},{"Append":{"frames":3,"size":40000,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":true,"max_age":{"secs":0,"nanos":40000000},"widen":false}}}}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":5},"end":{"group":1,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Write":{"group":0,"size":40000}},"Drain",{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":3,"past":0},"priority":0}}}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":true,"max_age":null,"widen":false}}}}}]}
```

### Rust and JavaScript parity

`js/net/src/cache-oracle.replay.test.ts:1-2` omits `relays` and `capacity`
(replacing the relay chain with one publisher over one or two links), so
passing the JS replay alone does not exercise the full-cache path. Inspect
`js/net/src/cache.ts`, `js/net/src/track.ts`, and
`js/net/src/lite/publisher.ts` directly (and add a focused JS test if the
pressure/retry mechanism exists in `@moq/net`) before concluding JS is
unaffected. Sync JS in the same PR per `AGENTS.md` if the logic is mirrored
(and run `just test interop --all`).

### Verification

- Update `found_bugs_stay_fixed` in
  `rs/moq-net/tests/integration/cache_oracle/mod.rs:241-256` (if not already
  updated by a sibling quest) so it reads `env("KIO_SIM_SEED", SEED)` instead
  of hardcoding `SEED` (and treats a set `KIO_SIM_SEED` as non-default so
  FIFO/seed-6 `KNOWN` expectations stay scoped to default runs). Otherwise
  `Replay::run` overwrites `KIO_SIM_SEED` with `6` and never exercises seed 206.
- Confirm the pinned vector hits the 32,768-poll livelock before the fix under
  `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (and confirm
  `MOQ_CACHE_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just test cache-oracle`
  reproduces it before the fix) and passes cleanly after the fix under both
  default and random/probe schedules:
  - `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add a focused deterministic unit/model test in `rs/moq-net` that fails before
  the fix with `KIO_SIM_SCHEDULE` and `KIO_SIM_PROBE` unset and runs in normal
  `just ci` to enforce the bounded-progress invariant under a full cache (since
  CI runs `found_bugs_stay_fixed` only under default FIFO/seed-6 without
  probing).
- Run `just js fast net cache-oracle.replay`, `just ci`, and
  `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#14330](https://github.com/moq-dev/moq/issues/14330)
