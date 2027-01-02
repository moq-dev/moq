# [S] Reduce CPU and timeout-teardown overhead in js/net cold lite-07 history test

## Goal

Profile and reduce CPU time in `js/net/src/history_after_live.test.ts`'s 2-hop
relay cases (specifically `lite-07 through a cold relay, passthrough=false`) so
they still exercise multiple `FILL_WORK` fill batches and preserve all
ordered-history, live-edge, and timeout-teardown assertions well within Bun's
5 s deadline, without investing in legacy `js/net` engine rewrites.

## Plan

Observed in local ARM64 Linux `just ci` (not a release check or Nightly batch),
so routed to `0.22.0/test-flakes-16` per [quest/README.md](/quest/README.md).

Active failure ([#15212](https://github.com/moq-dev/moq/issues/15212)):
`history after a finished live-edge read, lite-07 through a cold relay, passthrough=false`
timed out after Bun's 5,000 ms deadline and took `9797.80ms` total.

Verified code pointers:

- `js/net/src/history_after_live.test.ts:164-202` (`:183`):
  [PR #14854](https://github.com/moq-dev/moq/pull/14854) reduced the group
  count from `200` to `101` only for `hops[0] === L6 && hops[1] === L7`,
  leaving `[L7, L7]` cold relay (and the other 2-hop matrix entries) at 200
  groups × 5 frames = 1,000 frames across 2 mock hops / 4 sessions.
- `js/net/src/lite/subscriber.ts:441` and `:2744-2762`: `FILL_WORK = 1024` and
  `#driveFills` yield cadence.
- `js/net/src/fixture.test-util.ts:14-35`: `onTestFinished` calls
  `scope.dispose()` and then `await advancing`; investigate why the aborted
  test spent ~4.8 s past the 5,000 ms timeout (`9797.80ms` total) waiting on
  `await advancing`.

Scope boundary: do **not** refactor legacy `js/net/src/lite/subscriber.ts`
internals that [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)
deletes. `cutover-js.md` explicitly keeps `js/net/src/history_after_live.test.ts`
across the cutover, so fixing the test and `fixture()` teardown now helps both
today and post-cutover.

Steps:

1. **Profile first (without loading the host CPU)**: profile
   `js/net/src/history_after_live.test.ts` on `main` across its 2-hop relay
   cases (especially `lite-07 through a cold relay, passthrough=false`) and
   inspect why `onTestFinished`'s `await advancing` took ~4.8 s after the 5 s
   timeout.
2. **Fix the test and teardown at their cause**:
   - Reduce CPU cost in `js/net/src/history_after_live.test.ts`'s 2-hop relay
     cases while ensuring they still span multiple `FILL_WORK` (`1024`) fill
     batches in `#driveFills` and preserve every ordered-history, live-edge,
     frame-count, and `transports[0].sendStreams.uni.length` assertion.
   - Fix any post-timeout stall in `js/net/src/fixture.test-util.ts` so
     `scope.dispose()` unwinds an in-flight `drive()`/`advance()` promptly
     without leaking sessions.
   - Never raise Bun's 5 s timeout, add retries, or reproduce by loading host
     CPU.
3. **Verify**: run `bun test src/history_after_live.test.ts` from `js/net`,
   `just js fast net`, and `just check origin/main`, confirming every case
   finishes well under 5 s and aborts tear down cleanly, with before/after
   timings in `## Validation`.

Public API: none. Wire: none.

## Closes

- [#15212](https://github.com/moq-dev/moq/issues/15212)

## Related

- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - deletes legacy `js/net/src/lite/subscriber.ts` while keeping `js/net/src/history_after_live.test.ts`
