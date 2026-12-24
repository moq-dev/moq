# [M] Deliver or report every owed group to JS ordered readers after a reconnect

## Goal

After a reconnect, a JS ordered reader gets every group still within its budget, or reports a gap.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; scope the fix to `js/net` (and `js/hang` or `js/publish` only if the current-`main` `nat-rebind` rerun isolates a caller-side cause beyond `js/net` ordered resume).

## Plan

Decided 2026-12-24 (maintainer, deliberate exception to the 2026-12-23 `js/net` `[M]` skip policy due to measured user harm):

- ✅ Plan as a `0.22.0` `[M]` quest covering both [#13596](https://github.com/moq-dev/moq/issues/13596) and [#13264](https://github.com/moq-dev/moq/issues/13264): first rerun `nat-rebind` on current `main` (originally measured at `813cb4c` before [#13499](https://github.com/moq-dev/moq/pull/13499), [#13477](https://github.com/moq-dev/moq/pull/13477), and [#13555](https://github.com/moq-dev/moq/pull/13555)), then port [#13184](https://github.com/moq-dev/moq/pull/13184) into `js/net` (rejected: skipping `js/net` `[M]` fixes until the `0.23` `rust2-wasm` cutover; splitting `#13596` and `#13264` into separate quests).

### 1. Rerun `nat-rebind` on current `main` and isolate residual loss

- [#13596](https://github.com/moq-dev/moq/issues/13596) was measured at `813cb4ca85355acf32abde8b81502b746869fc1c`, before [#13499](https://github.com/moq-dev/moq/pull/13499) (JS group read retry after route recovery), [#13477](https://github.com/moq-dev/moq/pull/13477) (live-join delay defaults), and [#13555](https://github.com/moq-dev/moq/pull/13555) (silent-session track finish).
- Rerun `quest gate nix develop --command python3 -m runner.voice .tmp/smoke --adapter moq-js-direct --profile nat-rebind` (and `--adapter moq-js-relay`) in `moq-dev/bench` against current `main`.
- Trace the full reader and reconnect chain (`adapters/voice-moq-js/agent.ts` -> `Container.Consumer` -> `Ordered` at `js/hang/src/container/consumer.ts:488` calling `ordered.nextItem()` at `:496` -> `js/net/src/resume.ts` and `js/net/src/track.ts`, plus `js/net/src/lite/subscriber.ts` and `js/publish` if any retained group fails to replay on the new session). Confirm whether any remaining `nat-rebind` speech loss comes solely from the `js/net` ordered-resume bug (`#13264`) or also from a reconnect/resubscription boundary in `js/net` or `js/hang`.

### 2. Port PR #13184 into `js/net`

- Culprit: [#12194](https://github.com/moq-dev/moq/pull/12194) left `#fillOwesBelow` (`js/net/src/resume.ts:1389`) and `hooks.owes` (`js/net/src/track.ts:8675`) missing the dead-route, unplaced-backfill, and gap-closeout cases fixed in Rust by [#13184](https://github.com/moq-dev/moq/pull/13184).
- First reproduce [#13264](https://github.com/moq-dev/moq/issues/13264) with a failing test in `js/net/src/resume.test.ts` (group 0 read, group 1 cut partway, group 2 whole, route aborted with `SessionClosed`, replacement route served with groups 1..3: `ordered.tryNextItem()` currently returns `0, 2, 3` with no gap for group 1).
- Port the settled Rust design from [#13184](https://github.com/moq-dev/moq/pull/13184) (`rs/moq-net/src/model/resume/reader.rs`, `rs/moq-net/src/model/resume/subscriber.rs`, `rs/moq-net/src/model/track/{consumer,cursor,miss,subscriber}.rs`) into `js/net/src/resume.ts` and `js/net/src/track.ts`:
  - **Dead route not replaced yet (`diedOwingBelow`)**: hold back a whole group above an unread/lost key on a dead serving copy within the reader's delay budget until a replacement route arrives, answers, or the budget expires; once the route concludes with no replacement left, hand out what it holds after reporting the gap.
  - **Backfill parked below held groups, unplaced time start, and quiet replacement (`#fillOwesBelow` / `hooks.owes` / `#waitOwed`)**: count a backfill copy whose time start is not placed yet (`#awaitsTimeAnswer`), a replacement copy that has not yet delivered a group (`fillsFromStart` / quiet replacement asking below feed start once its start declares above the lost keys), and a backfill parked below groups it holds as owing, keeping that copy alive until those groups are read or given up.
  - **Unified gap close-out (`#takeDrops` / `lostBelow`)**: in `js/net/src/resume.ts:2140` (`#takeDrops`), close out every owed key below a passed group that a route change left missing (whether refused, expired by budget, failed backfill, or concluded route) in one place rather than relying only on per-copy verdicts, subtracting recorded skips and keys inside whole-group spans (`outsideSpans` plus a remembered `spanned` tail kept after a copy is dropped), and never reporting keys below the lowest known group (`first`: handed out, arrived even if cut, or live-join placed, remembered past copy drop).
  - **Bounded wait memory**: keep no per-group state accumulating while an ordered reader waits below a missing group; resolve passed groups from the cache when the wait ends.
- Fix any additional `nat-rebind` reconnect loss isolated in Step 1 with a matching deterministic unit test.

### 3. Verification

- Port the `#13184` regression suite into `js/net/src/resume.test.ts` (lost group below a finished group, dead route not replaced yet, backfill with unplaced time start, backfill parked below held groups, quiet replacement, budget expiry leaving a gap, concluded route leaving a gap, first-group floor, whole-group span suppression, and bounded wait memory). Confirm each new test fails before the fix and passes after.
- Rerun `moq-dev/bench` `nat-rebind` (`moq-js-direct` and `moq-js-relay`) and confirm groups still within the 750 ms budget replay without silent speech loss (or any expired span is reported as a gap).
- Run `just check` and `just api-diff --deny` (and `just test interop --all` if wire/session handling changes).

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13596](https://github.com/moq-dev/moq/issues/13596)
- [#13264](https://github.com/moq-dev/moq/issues/13264)

## Related

- [PR #13184](https://github.com/moq-dev/moq/pull/13184) - Rust ordered session-loss gap fix to port into `js/net`
- [Groups arriving after a reconnected publisher withdraws](/quest/0.22.0/js-net-reconnect-late-uni-withdrawal.md) - sibling `js/net` reconnect delivery quest
- [End JS live reads of finished tracks after aborted groups](/quest/0.22.0/js-live-read-finished-aborted-group.md) - adjacent `js/net` ordered/live completion work
- [Retire hand-written JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - `0.23` cutover; this `0.22.0` fix is an explicit exception due to measured voice reconnect loss
