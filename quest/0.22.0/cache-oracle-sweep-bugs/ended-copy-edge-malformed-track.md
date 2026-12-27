# [M] Stop ended_copy_edge from losing group 0 with MalformedTrack under seed 206

## Goal

Ensure an idle warm relay copy receiving `SUBSCRIBE_END` followed by
`SUBSCRIBE_START` and `SUBSCRIBE_SKIP` from an ended upstream relay copy
delivers group `0` cleanly instead of aborting with `Stream(MalformedTrack)`,
so the existing `vectors/cache-oracle/cases/ended_copy_edge.json` vector passes
under `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` with no
`KNOWN` exemption in `rs/moq-net/tests/integration/cache_oracle/mod.rs`,
guarded by a focused deterministic regression test that runs in normal
`just ci` and kept in sync with `@moq/net` via direct JS source inspection.

Boundaries and non-goals:

- No public API or wire-format changes (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Do not weaken `TrackState::judge` to ignore genuinely contradictory upstream
  answers: an idle copy that held an object and then receives an authoritative
  empty answer or a `largest` behind that held object must still fail with
  `Error::MalformedTrack` and evict its cache.
- Do not add a `KNOWN` exemption for `ended_copy_edge` or weaken
  `Rule::Owed` in the cache-oracle harness.
- The reported failure predates the full-cache recovery change in
  [#14462](https://github.com/moq-dev/moq/pull/14462). This vector has no
  cache capacity limit.

## Plan

### Root-cause investigation (`origin/main`)

In [#14470](https://github.com/moq-dev/moq/issues/14470), replaying the
existing `vectors/cache-oracle/cases/ended_copy_edge.json:1-58` (3 relays,
7 ms latency, 24 ms racing pace, unbounded cache, no `max_age`) under
`KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` failed in both
debug and release builds on the reported base.

- Read `0` at hop `2` warms the relay chain with group `0`.
- Read `2` at `192 ms` asks for `Time(0)` through three relays. Direct and
  cold paths both deliver group `0`.
- On the warm path, the last warm relay receives `END(73)`, `START(0)`,
  `SKIP(1..6)` in that order, aborts with `Stream(MalformedTrack)` without
  delivering any group (`Rule::Owed`), and its downstream sees no verdicts.

Inspect these verified code sites on `origin/main`:

- `rs/moq-net/tests/integration/cache_oracle/mod.rs:229-266` already reads
  `KIO_SIM_SEED` in `found_bugs_stay_fixed` via
  [#14463](https://github.com/moq-dev/moq/pull/14463). Use the seed-206
  replay alongside a focused deterministic regression test in normal
  `just ci`, which uses the default seed of 6.
- **Publisher `END`-before-`START` and ended-copy `largest`**:
  - `rs/moq-net/src/lite/publisher/run.rs:1528-1553` (`Recv::Boundary` buffers
    `SubscribeResponse::End` immediately on Lite-07 before delivery resolves)
    and `:1555-1604` (`Recv::Finished` calling `resolve_held`).
  - `rs/moq-net/src/lite/publisher/run.rs:2246-2275` (`TrackRun::largest` and
    `settled_largest`), `:2344-2373` (`resolve_held`), and `:2465-2492`
    (`resolve` computing `largest = self.largest(...)` and emitting
    `SubscribeStart`).
  - `rs/moq-net/src/model/track/subscriber.rs:1765-1780` (`knows_edge`) and
    `:2364-2380` (`poll_live`), together with
    `rs/moq-net/src/model/track/state/readers.rs:32-39`
    (`TrackState::knows_edge`): once an upstream relay copy receives
    `SUBSCRIBE_END(73)` (setting `self.declared().is_some()`), `knows_edge()`
    turns `true` even before that copy knows any group or upstream `largest`.
    Check whether `poll_live` returns `Ready(None)` and `peek_largest()`
    returns `None`, causing `TrackRun::largest` to report `lite::Edge::Empty`
    before the copy learns about group `0`.
- **Subscriber `END` -> `START` -> `judge` -> `MalformedTrack`**:
  - `rs/moq-net/src/lite/subscriber/serve.rs:1473-1526` (`ServeLoop::apply_starts`),
    `:1529-1575` (`ServeLoop::apply_response` applying `End(73)` via
    `finish_at` before `Start(0)` arrives), `:2270-2272` (`ServeLoop::poll`
    turning an `apply_starts` error into `ServeEnd::GiveBack(err)`), and
    `:641-647` (`ServeEnd::GiveBack` aborting `serve_loop.serving`).
  - `rs/moq-net/src/model/track/state/lifecycle.rs:759-778` (`set_idle`
    recording `Feed::Idle { newest, held }` for cached group `0`),
    `:792-821` (`set_live` and `set_live_ahead` calling `self.judge`), and
    `:854-879` (`TrackState::judge` returning `Error::MalformedTrack` and
    evicting all cached groups when `largest` is `None` or `< held`).

Trace the exact wire frames emitted by relay 1 and processed by relay 2 in
`ended_copy_edge` under seed 206 (`KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`)
and fix the root cause: an ended upstream relay copy that has a non-zero
boundary (`END(73)`) without knowing its largest object must not falsely
report `Edge::Empty` (nor trigger a false `MalformedTrack` when an idle warm
copy receives `END` before `START`/`SKIP`), while keeping `TrackState::judge`
strict against genuinely contradictory answers behind a held object.

### Counterexample to preserve

Add a focused counterexample test where an idle warm copy holding group `0`
receives an authoritative `SUBSCRIBE_START` whose `largest` is genuinely empty
(e.g., an empty track / reset track) or strictly behind the held object.
Verify `TrackState::judge` still fails the copy with `Error::MalformedTrack`
and evicts the stale cache rather than serving mismatched content.

### Rust and JavaScript parity

`js/net/src/cache-oracle.replay.test.ts:1-2` omits `relays` and `capacity`
(replacing the relay chain with one publisher over one or two links), so
passing the JS replay alone does not prove `@moq/net` is unaffected. Inspect
the mirrored JS sources directly before concluding JS is unaffected:

- `js/net/src/track.ts:2770-2779` (`hooks.answerEdge` and `knowsEdge`, which
  returns `true` when `producer.#state.end.peek() !== undefined`) and
  `:3084-3095` (`hooks.reportedLargest`).
- `js/net/src/lite/publisher.ts:2147-2155` (`edge(position)` returning
  `"empty"` when `knowsEdge` is true and `position === undefined`),
  `:2497-2503` (`settledLargest`), `:2645-2664` (`sendEnd`), and
  `:1577-1592` (track resolution `newest` / `peekLargest`).
- `js/net/src/lite/subscriber.ts:3158-3220` (`runResponses` `start`/`end`
  ordering) and `:3268-3306` (`#started` and `#applyStarts`).

If `@moq/net` shares the ended-copy `Edge::Empty` or `END`-before-`START`
defect, fix both Rust and JS in the same PR per `AGENTS.md`, add a focused JS
regression test, and run `just test interop --all`.

### Verification

- Confirm `vectors/cache-oracle/cases/ended_copy_edge.json` reproduces
  `Stream(MalformedTrack)` / `Rule::Owed` before the fix under
  `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` and passes twice
  in fresh processes after the fix (with no `KNOWN` entry added):
  - `KIO_SIM_SEED=206 KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused deterministic Rust regression tests that run in normal `just ci`
  (with `KIO_SIM_SCHEDULE` and `KIO_SIM_PROBE` unset):
  1. An idle warm relay copy holding group `0` receiving `SUBSCRIBE_END`
     followed by `SUBSCRIBE_START` / `SUBSCRIBE_SKIP` from an ended upstream
     copy delivers group `0` cleanly without aborting with `MalformedTrack`.
  2. Counterexample proving a genuinely empty or behind-cache authoritative
     `largest` on an idle warm copy still fails with `Error::MalformedTrack`
     and evicts the cache.
- Re-run the seed 206 sweep under random/probe scheduling:
  - `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 MOQ_CACHE_SEED=206 MOQ_CACHE_CASES=250 just test cache-oracle`
- Run `just js fast net cache-oracle.replay`, `just ci`, and
  `just api-diff --deny --changed=origin/main` (plus `just test interop --all`
  if JS changes).

Public API: none. Wire: none.

## Closes

- [#14470](https://github.com/moq-dev/moq/issues/14470)

## Related

- [#14462](https://github.com/moq-dev/moq/pull/14462) - separate full-cache relay livelock under seed 206
- [#14463](https://github.com/moq-dev/moq/pull/14463) - added `KIO_SIM_SEED` support to `found_bugs_stay_fixed`
- [/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md](/quest/0.22.0/cache-oracle-sweep-bugs/warm-relay-aborted-successor-history.md) - sibling warm-relay group-0 loss quest ([#14418](https://github.com/moq-dev/moq/issues/14418))
