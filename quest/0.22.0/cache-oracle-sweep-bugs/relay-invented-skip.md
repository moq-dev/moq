# [M] Stop relays from inventing SUBSCRIBE_SKIP for unskipped groups

## Goal

A relay never emits `SUBSCRIBE_SKIP` for any group key that no publisher
declared skipped (`Rule::Skipped`), upholding `AGENTS.md`'s cache correctness
rule ("never invent content, skips, or track ends"). The 2-relay racing script
from [#14368](https://github.com/moq-dev/moq/issues/14368) passes and is pinned
under `vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: no public API or wire-format changes
(`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes);
keep legitimate `SUBSCRIBE_SKIP` forwarding for spans the publisher actually
declared skipped or covered inside a whole group's `GROUP_END` span.

## Plan

### Root-cause investigation (`origin/main`)

[#14368](https://github.com/moq-dev/moq/issues/14368) reproduces on `main` in
`a_racing_cache_stays_lawful` (`MOQ_CACHE_SEED=17 MOQ_CACHE_CASES=250`, under
the default FIFO/no-probe schedule of a plain test run; verify under random/
probe too). Reads are 0-indexed, so Read 3 is the script's final step
(`Fetch { at: { group: 10, past: 0 } }` at `hop: 1`, through both relays).
`pick` selects `10 % 3 = 1` among the three groups (`0`, `22`, `44`), fetching
published, still-open group `22`. `Warm hop 0` in the breach text is the
viewer's last link (`Report::link` in `check.rs`), not relay hop 0: the relay
behind the second hop emits `SUBSCRIBE_SKIP 22..23` for that requested,
existing group `22` though no publisher skipped it.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/src/lite/publisher/run.rs:1875-1968` (`skip_unended`,
  `skip_spanned`, `name_track_start`):
  - `skip_unended` (`:1875-1902`): emits `Hole::Skip` over `key + 1..end` once
    an unended group's `watch.poll_end` resolves; verify `end` cannot span past
    an actual whole `GROUP_END` or cover a key whose publisher never skipped it
    (e.g., an open group ended `Skipped` or retracted).
  - `skip_spanned` (`:1910-1940`): emits `Hole::Skip` over `at..end` for a
    placed range inside a held whole group's span; verify `span` and `at..end`
    cannot name a key outside a valid whole span.
  - `name_track_start` (`:1948-1968`): emits `Hole::Skip` over untold gaps in
    `0..from` when `self.track.skipped_below(from) == from`.
- `rs/moq-net/src/model/track/state/drops.rs:408-455` (`TrackState::skip_to`,
  `settle_run`): check whether a received/relayed copy or a `Finish`/append
  sequence with `history = true` can call `skip_to` / `settle_run` or convert a
  `Hole::Drop` / missing key into `Hole::Skip`.
- `rs/moq-net/src/lite/subscriber/serve.rs:1670-1690` (`SubscribeResponse::Skip`)
  and `rs/moq-net/src/model/track/state/shedding.rs:105-115` (`let_go` calling
  `skip_from` over `key + 1..end` for `slot.finished_end()`): check whether a
  group whose end was aborted/skipped or received out of order records a false
  skip range into `drops.map` that the relay then forwards on the fetch.

### Shrunk script to pin under `vectors/cache-oracle/cases/`

Pin the shrunk script from [#14368](https://github.com/moq-dev/moq/issues/14368)
under `vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`:

```json
{"pace":{"Racing":{"secs":0,"nanos":11000000}},"relays":2,"latency":{"secs":0,"nanos":7000000},"max_age":null,"capacity":null,"twin":false,"history":true,"steps":[{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":0,"past":5},"end":{"group":0,"past":5},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Open","hole":"Dropped"}},{"Read":{"hop":1,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},"Finish",{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"End":{"group":0,"end":"Skipped"}},{"Read":{"hop":1,"read":{"Fetch":{"at":{"group":10,"past":0},"priority":0}}}}]}
```

### Rust and JavaScript parity

Inspect the mirrored paths in `@moq/net`:

- `js/net/src/track.ts:4718-4755` (`#settleHead`, `#settleRun` mirroring
  `skip_to` and `settle_run`).
- `js/net/src/lite/publisher.ts:2420-2435` (`trackStartOwed` mirroring
  `name_track_start`), `:2155` and `:3000-3015` (`spannedOwed` mirroring
  `skip_spanned`), and `skipHole()` call sites at `:2810-2835`.
- `js/net/src/cache-oracle.replay.test.ts` (replays the new vector
  automatically, though it only covers the viewer side without the 2-relay
  chain; inspect the mirrored JS source above and add a focused JS test if the
  bug exists there before concluding JS is unaffected).

If the bug is mirrored in `js/net`, fix both Rust and JS in the same PR per
`AGENTS.md`, add matching JS unit coverage, and run `just test interop --all`.

### Verification

- Confirm the pinned vector fails with `Rule::Skipped` in both fresh-process
  runs before the fix and passes twice in fresh processes after the fix:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Re-run the sweep under both FIFO (matching a plain test run's default
  schedule) and `test/cache-oracle.sh`'s random/probe default to confirm the
  `Rule::Skipped` breach is gone:
  - `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 MOQ_CACHE_SEED=17 MOQ_CACHE_CASES=250 just test cache-oracle`
  - `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=17 MOQ_CACHE_CASES=250 just test cache-oracle`
- Add a focused Rust unit/model regression test (and JS test if mirrored)
  proving a relay never turns a non-skipped gap or open/retracted group into
  `SUBSCRIBE_SKIP`.
- Run `just js fast net cache-oracle.replay`, the resumed reader checks in
  `rs/moq-net/verify/README.md`, `just ci`, and
  `just api-diff --deny --changed=origin/main` (plus `just test interop --all`
  if JS changes).

Public API: none. Wire: none.

## Closes

- [#14368](https://github.com/moq-dev/moq/issues/14368)
