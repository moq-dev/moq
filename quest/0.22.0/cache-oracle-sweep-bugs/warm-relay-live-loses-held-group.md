# [M] Stop warm-relay live reads from losing held groups

## Goal

A live read arriving at a warm relay receives every fresh group that a cold
relay serves, including groups already held in the relay's cache from earlier
bounded reads, fetches, or live reads. All three shrunk scripts from
[#14329](https://github.com/moq-dev/moq/issues/14329) pass and are pinned under
`vectors/cache-oracle/cases/` with no `KNOWN` entry in
`rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: no public API or wire-format changes
(`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes);
preserve [#14272](https://github.com/moq-dev/moq/pull/14272)'s fixes for
unplaced reads so none of the six [#14198](https://github.com/moq-dev/moq/issues/14198)
vectors regress.

## Plan

### Root-cause investigation (`origin/main`)

[#14329](https://github.com/moq-dev/moq/issues/14329) reports `Rule::Lost`
(`a warm relay lost group 0 a cold one serves`) across seeds 203, 204, and 206
in `a_cache_serves_nothing_past_its_max_age`
(`MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000 just test cache-oracle`), and notes
that seeds 203 and 204 passed on [#14304](https://github.com/moq-dev/moq/pull/14304)
before it merged `main` containing [#14272](https://github.com/moq-dev/moq/pull/14272)
(`1ce019347b`).

Verify the [#14272](https://github.com/moq-dev/moq/pull/14272) regression across
these verified code sites on `origin/main`:

- `rs/moq-net/src/lite/subscriber/subscribe.rs:375-481` (`SubStream::withheld`,
  `fed`, `unplaced`, `delivers`, plus `starts.retain` at `:601-606`): check how
  `withheld` and `delivers` classify a live read arriving after an answered
  bounded range or fetch, and whether `fed` omits or miscomputes groups the
  live read needs.
- `rs/moq-net/src/model/track/state/lifecycle.rs:422-427`
  (`TrackState::serves_bounded`): check whether `serves_bounded` or `readable`
  diverges for open vs. bounded windows on a warmed copy.
- `rs/moq-net/src/model/track/subscriber.rs:486-505`
  (`Subscriber::poll_group_in` `parked` fast path): check whether skipping
  `poll_group_unsettled` / `settle_record` on a parked read leaves a live reader
  unable to see newly fed or already-held groups when another read changes
  placement or feed state.
- `rs/moq-net/src/model/track/miss.rs:1405-1508` (`Misses` `unresolved` /
  `awaited` / `clip_span` / `deferred` handling): check whether `unresolved` or
  deferred gap clipping suppresses or drops a held/fillable group when a live
  join arrives beside prior reads.

Check explicitly whether the third shrunk script (`max_age: 0, history: true`,
with `End { group: 0, end: "Skipped" }`) shares the same
[#14272](https://github.com/moq-dev/moq/pull/14272) root cause as the first two
(`max_age: 9s`, `history: false`) or exposes a second bug in warm-relay live
delivery. All three scripts must pass before closing
[#14329](https://github.com/moq-dev/moq/issues/14329). Verify blame/bisection
for `quest pr caused-by` before finalizing the PR.

### Shrunk scripts to pin under `vectors/cache-oracle/cases/`

Pin each of the three scripts from [#14329](https://github.com/moq-dev/moq/issues/14329)
as its own JSON file under `vectors/cache-oracle/cases/` (with descriptive names
and no `KNOWN` entry in `rs/moq-net/tests/integration/cache_oracle/mod.rs:64-103`):

1. Bounded read + fetch followed by live read (`max_age: 9s`, loses group 0):

   ```json
   {"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":9,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Range":{"start":null,"end":{"group":0,"past":0},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":2,"past":0},"priority":0}}}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":9,"nanos":0},"widen":false}}}}}]}
   ```

2. Fetch + narrower live read followed by wider live read (`max_age: 9s`):

   ```json
   {"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":9,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":0,"nanos":0},"widen":false}}}}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":5,"nanos":0},"widen":false}}}}}]}
   ```

3. Live read + bounded range + open group ended `Skipped` (`max_age: 0, history: true`):

   ```json
   {"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":0,"nanos":0},"capacity":null,"twin":false,"history":true,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Dropped"}},{"Read":{"hop":0,"read":{"Range":{"start":{"group":2,"past":0},"end":{"group":1,"past":5},"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"End":{"group":0,"end":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}}]}
   ```

### Rust and JavaScript parity

Adding files under `vectors/cache-oracle/cases/` automatically runs them in
`js/net/src/cache-oracle.replay.test.ts:563-582`, but that viewer-side replay
replaces the relay chain with one publisher over one or two links (`:1-2`,
omitting `relays` and `capacity`), and its `canLose` excuses non-newest groups
whenever `max_age` is set. Passing the JS replay therefore does not prove
`@moq/net` is unaffected. Inspect `js/net/src/track.ts`,
`js/net/src/lite/subscriber.ts`, and `js/net/src/lite/publisher.ts` directly
(and add a focused JS test exercising the mirrored state transition if the path
exists) before concluding JS is unaffected. If JS shares the bug, fix both
sides and add focused tests in the same PR per `AGENTS.md` (and run
`just test interop --all`).

### Verification

- Confirm all three pinned vectors fail with `Rule::Lost` before the fix and
  pass twice in fresh processes after the fix via `found_bugs_stay_fixed`:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Re-run `MOQ_CACHE_SEED=203 MOQ_CACHE_CASES=1000 just test cache-oracle` (and
  seeds 204 and 206) to confirm the `Rule::Lost` breach is gone.
- Add focused unit/model regression tests in `rs/moq-net` covering the root
  cause without relying only on the integration replay.
- Run `just js fast net cache-oracle.replay`, the resumed reader checks in
  `rs/moq-net/verify/README.md`, `just ci`, and
  `just api-diff --deny --changed=origin/main` (plus `just test interop --all`
  if JS changes).

Public API: none. Wire: none.

## Closes

- [#14329](https://github.com/moq-dev/moq/issues/14329)

## Related

- [#14272](https://github.com/moq-dev/moq/pull/14272) - suspected regressing PR for unplaced reads
- [#14304](https://github.com/moq-dev/moq/pull/14304) - where seeds 203/204 first exposed this regression after merging `main`
