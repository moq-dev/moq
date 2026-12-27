# [M] Fix JS range-table switch delivering stale group 10000

## Goal

Fix the two JS-only defects behind the `range table switch` stale-group `10000` delivery failure (`rs/moq-net/tests/range-table.json:80`, run by `js/net/src/range-table.test.ts:299-354`): shared reader-closeable consumers poisoning `sink.timeline`, and premature `untilAbandoned` cancellation of `filling === "range"` groups before their first frame lands. Both an active switching reader and a post-switch reader must reliably receive only `[20000, 1000000, 1020000]` even when the publisher genuinely delivers `10000` alongside a delayed `20000`, without re-adding a `known` skip, adding any timer/grace wait, or weakening unwanted-fill cancellation guarantees (guarded by `copy_fill.test.ts` for main-subscription fills and a new dedicated `filling === "range"` cancellation test).

Non-goals:
- Re-adding `"known": [{ "mode": "switch", "lang": "js" }]` to `rs/moq-net/tests/range-table.json:80`.
- Adding a timer loop, artificial grace-wait timer, sleep, or retry (violates `AGENTS.md` and [#14229](https://github.com/moq-dev/moq/pull/14229)'s Maintainer decision).
- Waiting for `GROUP_END` or waiting behind a reported-only edge (`#reportedEdge`) before handing out a group (conflicts with [#14229](https://github.com/moq-dev/moq/pull/14229)'s recorded decisions and is unrelated to this failure).
- Public API or wire changes.

## Plan

Imported 2026-12-26 from [#14311](https://github.com/moq-dev/moq/issues/14311) (merge-queue run `51989250664`, failing `switch: delivered` with `[10000, 20000, 1000000, 1020000]`).

### Correction to the issue report, masking by #14373, and alignment with #14229

The issue report attributed this failure to "#14229 removed the JS grace-wait timer (where #14229 noted a stale group in JS can be handed out briefly before its end arrives)". Direct inspection of [#14229](https://github.com/moq-dev/moq/pull/14229) and a live reproduction trace on pre-[#14373](https://github.com/moq-dev/moq/pull/14373) `main` show that neither `GROUP_END` nor `#reportedEdge` is involved. Merged PR [#14373](https://github.com/moq-dev/moq/pull/14373) now masks the `range-table.json:80` table case on `origin/main` (upstream no longer sends `0` and `10000` for that exact script, so the table case passes without a fix even though both underlying JS defects remain in code and still trigger whenever upstream genuinely delivers `10000`, e.g., when another reader shares the ask):

- `rs/moq-net/tests/range-table.json:80` has no `span` (every group closes with bare `finish()`, never `GROUP_END`), and route `b` already holds `1000000` and `1020000` (`drift.held = 1000000n` / `1020000n`, not a reported-only edge).
- [#14229](https://github.com/moq-dev/moq/pull/14229) dropped a *proposed* `min(1s, max_age / 2)` timer, added `#reportedEdge` and `from: "fetched"` stamps (`js/net/src/track.ts:4453-4469`), and removed the `known` skip at `rs/moq-net/tests/range-table.json:80` after fixing the deterministic [#13702](https://github.com/moq-dev/moq/issues/13702) `unverified` refetch bug. Removing that skip exposed a separate intermittent JS race that prevents #14229's `from: "fetched"` stamp and `#recoveryUnaccounted` (`js/net/src/track.ts:6130-6155`) from working when `20000` is dropped before its first frame lands.
- Because the fix repairs JS timeline isolation and premature range-fill cancellation (with no `GROUP_END` wait, no reported-only wait, and no timer), it preserves every recorded decision in [#14229](https://github.com/moq-dev/moq/pull/14229) and enforces its Maintainer decision to keep a time-keyed fetched group's proven start after its payload copy is abandoned.

### Verified root cause

In `switch` mode (`js/net/src/range-table.test.ts:299-347`), `groups = [0, 10000, 20000, 1000000, 1020000]`. Route `a` delivers `20000` and `1020000` (head) to `reader` (`live: 100000`, ascending), stalls on `1000000`, then closes. Route `b` (warmed with `live: 10000`, holding `[1000000, 1020000]` and having dropped `[0, 1000000)` under `10 s`) takes over. `reader`'s backfill copy on `b` (capped below `1020000`, `drift.held = 1000000n`) opens a range recovery (`entry.filling === "range"` at `js/net/src/lite/subscriber.ts:2781`) for `[0, 1000000)`: the first recovery opens only `20000`, and streams `0` and `10000` open in a later recovery (not concurrently; on pre-[#14373](https://github.com/moq-dev/moq/pull/14373) `main`, or whenever an unbounded/history reader shares the ask).

When `20000`'s Group Stream header lands on `b` before its first frame is read off the wire, two JS-only bugs combine:

1. **Reader-closeable consumer shared with `sink.timeline` (`js/net/src/track.ts:3977-4000, 4028-4041`, `js/net/src/group.ts:2690`)**:
   - `#mirror` inserts the *same* `GroupConsumer` instance (`dst`) into both `sink.groups` and `sink.timeline`.
   - Before `20000`'s first frame arrives, `js/net/src/resume.ts:2128-2133` (`#tryGroup`) pops `dst` from `b`'s backfill subscriber, sees `!deliverable` (since `reader` already got `20000` from route `a`), and calls `recv.group.close()`.
   - `dst.close()` (`#release(undefined)` at `js/net/src/group.ts:2690`) sets `dst.#state.closed.set(null)` (a clean close, not an `Error`) while `frameCount === 0`.
   - When `20000`'s `GroupProducer` then aborts, `#withhold(entry)` (`js/net/src/track.ts:4033`) skips `sink` (`if (index < 0) continue;`) because `dst` was already popped from `sink.groups`.
   - `sink.timeline` now holds `20000` as `{ frameCount: 0, closed: null, failed: undefined, groupStarted: true, groupMinimum: undefined }`, a fake empty cleanly-finished group. `#recoveryUnaccounted` (`js/net/src/track.ts:6130-6155`) sees `groupStarted === true` and `groupMinimum === undefined` and skips straight over `20000` to `1000000`, and `#askFills` (`js/net/src/track.ts:7648-7655`) treats `20000` as still present and never re-asks it.
   - Contrast Rust: `TrackState.lookup` holds `group::Handle`, separate from each reader's `group::Consumer`, so dropping a `Consumer` never mutates the track's `Slot`.

2. **Premature `untilAbandoned` cancellation of range-fill groups before the first frame (`js/net/src/lite/subscriber.ts:4028, 4425-4438`, `js/net/src/track.ts:4431, 4453-4469`)**:
   - Closing `dst` drops the only reader of `20000`'s `GroupProducer`, flipping `group.demand().wanted` to `false`.
   - Because `entry.filling === "range"`, `js/net/src/lite/subscriber.ts:4028` races `readFrames` against `untilAbandoned(producer, frames)` and immediately aborts `20000` with `Cancel` *before its first frame arrives*.
   - Contrast Rust (`rs/moq-net/src/lite/subscriber/ingest.rs:420-427`, `rs/moq-net/src/lite/subscriber/state.rs:318-320, 755, 870`): range recoveries use `OpenedTarget::Copy(track)` (never cancelling individual groups on `poll_unwanted`), and even single-group `OpenedTarget::Fill` checks `readers.poll_unwanted` alongside `group.handle().poll_unwanted` and polls `ingest.poll` first.
   - Because JS cancels `20000` before its first frame arrives, `hooks.groupProgress` (`js/net/src/track.ts:4453-4469`) never runs for `total === hooks.groupOffset(group) + 1` and `20000` never writes its `from: "fetched"` stamp in `#stamps`. Meanwhile `this.#fills.arrived(20000n)` (`:4431`) already ran at header arrival and the fill closes, leaving `fills.covered(10001n, 1000000n, asker)` empty.
   - When `10000` lands next, `#stamps` is `[0: fetched, 10000: fetched, 1000000: held, 1020000: held]` (missing `20000`), so `10000`'s reach jumps to `1000000` (2 ms behind `1000002`, well inside `100 s`), `#recoveryUnaccounted` returns `false`, and `b` hands out `10000` to the switching reader. Worse, because `b`'s cache keeps `10000` without a `20000` stamp, the post-switch `after` reader's `#joinedAt(1020000n, 100000)` (`js/net/src/track.ts:7025-7039`) also walks straight to `10000` (`joined = 10000n`) and hands out `10000`.

### Settled decisions

- Decided 2026-12-26 (maintainer delegated to adversarial advice): ✅ hold `untilAbandoned` on a `filling === "range"` group until its first frame lands or the track has no readers, together with timeline isolation (rejected: never cancelling, which keeps abandoned groups downloading while anyone reads the track and dropped `max_age_cache.test.ts` cancels from 3 to 0 in an instrumented trace; immediate cancellation, which still delivers `10000` even with isolation).

### Approach

1. **Isolate `sink.timeline` from reader-closeable consumers (`js/net/src/track.ts`)**:
   - Never let `consumer.close()` mutate the track/sink timeline's view of a cached group. Do **not** reuse `#mirrorOf(entry, false)` for open groups: `GroupProducer.mirror()` calls `this.#attach(dst, true)` at `js/net/src/group.ts:718`, which counts as a reader (disabling unwanted cancellation) and tees/buffers later frame payloads. Instead, give `sink.timeline` a read-only view of `entry.group`'s own state (no reader attachment, no payload buffering), keeping the reader's `dst` consumer solely for delivery in `sink.groups`.
   - Update `#withhold(entry)` (`js/net/src/track.ts:4028-4041`) so an aborted group is removed from every sink's `timeline` (and triggers `lose(sink, key)` + `timelineChanged`) regardless of whether that sink already popped its consumer from `sink.groups`.

2. **Hold `untilAbandoned` on `filling === "range"` groups until the first frame lands or the track has no readers (`js/net/src/lite/subscriber.ts`)**:
   - Deliberate difference from Rust (`rs/moq-net/src/lite/subscriber/ingest.rs:420-427`, where `OpenedTarget::Copy` never cancels individual groups): at `js/net/src/lite/subscriber.ts:4028`, cancel a `filling === "range"` group when it is unwanted **and** either its **first frame** (not "frame 0", since groups can start at an offset `groupOffset(group)`) has landed **or** the track has no readers.
   - Keep racing `untilClosed` during the hold so empty/0-frame groups and resets settle through `readFrames`.
   - Detect the first frame via `hooks.groupProgress` (not a mirror), so the hold never registers a reader or buffers frames.
   - Stalled streams on lite-07 are **not** bounded by `quiet` timeout (`js/net/src/lite/subscriber.ts:2766` sets `grace` to `undefined` when `hasSkip(this.version)`, and `js/net/src/tail.ts:380` only runs `#quiet` when `grace !== undefined`); the real bounds are peer stream credit and `RangeFills.poll` cancelling the recovery once the track has no readers (`js/net/src/lite/fills.ts:430-435, 456-462`).

3. **Close the genuine wire-abort window in `#tryRecvGroup` (`js/net/src/track.ts`)**:
   - Keep this step for genuine wire resets, requiring its own deterministic failing test first before changing `#tryRecvGroup` / `#recoveryUnaccounted`.
   - Even with steps 1 and 2 fixed, if a peer or network legitimately resets `20000`'s stream before its first frame arrives while `10000` is already buffered in `sink.groups`, `#tryRecvGroup` (`js/net/src/track.ts:9528-9600`) evaluates buffered groups and `#recoveryUnaccounted(group, drift)` *before* `#askFills` (`:9600`) has re-probed the newly unjudged gap `[10001, 1000000)` left by `20000`'s abort.
   - Ensure `#recoveryUnaccounted` (or `#tryRecvGroup` before handing out a group below `drift.held`) probes/accounts for any unjudged miss in `(group.start, until)` (matching Rust's `misses.judge` / `recovery_unaccounted` behavior) so an aborted bounding fill is re-asked and awaited rather than leaking `10000`.

4. **Deterministic reproduction and verification**:
   - Add a deterministic regression in `js/net/src/track.test.ts` or `js/net/src/range-table.test.ts` that does not rely on timing luck and is not masked by [#14373](https://github.com/moq-dev/moq/pull/14373):
     1. Delay only `20000`'s first frame on the virtual clock while making the publisher genuinely deliver `10000` (e.g., an unbounded or history reader sharing the ask), and have the switching reader close already-delivered `20000` before its first frame arrives -> assert `20000` records its `from: "fetched"` stamp, `sink.timeline` never reports `20000` as an empty clean close, and neither the active reader nor a subsequent live join receives `10000`.
     2. Force a genuine wire reset of `20000` before its first frame while `10000` is buffered -> prove this fails first, then assert `10000` is not handed out before `20000` is refetched/settled.
   - Note that `js/net/src/lite/copy_fill.test.ts:445` and `:511` ride the main subscription (`entry.filling` is `undefined`) and do **not** exercise `entry.filling === "range"`, and `js/net/src/lite/max_age_cache.test.ts` only asserts groups read and bidi `asks()` (never asserting cancels, resets, or `wanted`; the 3-to-0 cancel drop above came from an instrumented trace). Add a dedicated test through `filling === "range"` asserting that an abandoned open group cancels once its first frame lands as the actual guard for range-fill cancellation, alongside keeping `copy_fill.test.ts` and `max_age_cache.test.ts` passing.
   - Run `js/net/src/range-table.test.ts`, `just ci`, `just test js-peers`, and `just api-diff --deny --changed=origin/main`.

### Residual note to check during implementation

On the pre-[#14373](https://github.com/moq-dev/moq/pull/14373) base, delaying `20000`'s first frame by 3 s with only steps 1 and 2 applied still caused the post-switch reader to receive `10000` (unverified hypothesis during prototyping: `#joinedAt` at `js/net/src/track.ts:7025-7039`, though `#joinedAt` checks `#presented(above)` by key so a frameless `20000` still in the timeline should already stop the walk). If regression 1 still fails for the post-switch reader after steps 1-3, fixing that failure is in scope for this quest (verify against Rust first to confirm expected behavior); file a separate follow-up only if an independent issue surfaces outside regression 1.

Public API: none. Wire: none.

## Closes

- [#14311](https://github.com/moq-dev/moq/issues/14311)

## Related

- [PR #14229](https://github.com/moq-dev/moq/pull/14229) - fixed [#13702](https://github.com/moq-dev/moq/issues/13702) and removed the `known` skip at `rs/moq-net/tests/range-table.json:80`
- [PR #14373](https://github.com/moq-dev/moq/pull/14373) - preserved max delay across relay fills, which masks the `range-table.json:80` script on `origin/main` without fixing these underlying JS defects
