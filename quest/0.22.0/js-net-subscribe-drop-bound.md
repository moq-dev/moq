# [M] Bound CPU and recovery subscriptions on SUBSCRIBE_DROP bursts

## Goal

Both the CPU work and the number of recovery subscriptions triggered by a burst
of separate `SUBSCRIBE_DROP`s inside a waiting reader's range stay bounded in
`js/net` (and in Rust `moq-net` if its recovery list is also exposed),
demonstrated by a benchmark swept over drop count.

Non-goals: changing public `@moq/net` / `moq-net` APIs or wire protocols; fixing
`SUBSCRIBE_SKIP` scaling in `#askFills` (tracked separately in
[moq-dev/moq#13106](https://github.com/moq-dev/moq/pull/13106)).

## Plan

Decided 2026-12-22 (afk, /quest-afk): plan bounding CPU work and recovery
subscription count on `SUBSCRIBE_DROP` bursts in `0.22.0` as a security/DoS fix
using message-sized multi-range lite-07 recovery batching, a bounded concurrent
cap for drop-driven recoveries only (leaving ordinary `#perRun` fills
concurrent), and linear-time `RangeFills.poll` run operations (alternatives:
defer to `0.22.x` or close because hand-written `js/net` retires in `0.23`,
rejected because a hostile publisher can freeze a viewer page for 16+ s in one
blocked turn; merging disjoint drops into one contiguous span, rejected because
coalescing across undropped gaps re-requests groups the main subscription is
already delivering and hides them from the main ask via `#cover`; serializing
all recoveries to 1 per track, rejected because `#perRun` uses `Recovery` for
ordinary concurrent fills on pre-lite-07 and finished lite-07 feeds).

Verified evidence on `origin/main` (distinct from
[moq-dev/moq#13102](https://github.com/moq-dev/moq/issues/13102) /
[moq-dev/moq#13106](https://github.com/moq-dev/moq/pull/13106), where `#askFills`
takes 92% of time on `SUBSCRIBE_SKIP`; here `#askFills` is only ~9%):

- With a `moq-lite-07` publisher sending N separate `SUBSCRIBE_DROP`s (every
  other group) in a single write inside a waiting `Front` reader's `0..` range,
  250 drops take 0.5 s, 500 take 2.5 s, 1,000 take 16.7 s in one blocked turn,
  and 4,104 do not finish after 25 s (drops outside the range take ~0.1 s).
- ~86% of CPU time is in `RangeFills.poll`
  (`js/net/src/lite/fills.ts:223,258,279,573`), where `refuse()` inserts every
  separate drop into `#toRecover`, `poll()` opens a separate `Recovery` per run
  (`:291`), and repeated full-array run operations (`clip` at `:573`, `#cover`,
  `insertRun`, `removeRun`, `runGaps`, and `#recovering.reduce(...)`) scale
  quadratically per poll (cubic across a burst).
- `Subscriber` (`js/net/src/lite/subscriber.ts:2625,2643,3129,3145`) maps each
  lite-07 `SUBSCRIBE_DROP` to a `scoped` refusal (`fills.refuse`), opening N+1
  separate recovery `SUBSCRIBE` streams for N separate dropped groups.
- Lite-07 `SUBSCRIBE` already carries a `ranges` array on the wire
  (`js/net/src/lite/subscriber.ts:2666-2680`, `subscribe.ts:361-364`,
  `fit.ts:46-77`), where each range holds its own exact `[start, end)` and
  optional `joined` `maxAge`, bounded by `MAX_MESSAGE_SIZE`.
- Rust `rs/moq-net/src/lite/subscriber/fills.rs:126,456,463` stores
  `recoveries: Vec<Recovery>` and pushes one `Recovery::new` per run in
  `self.recover`, so it must be checked and bounded against the same burst.

Steps:

1. **Batch disjoint lite-07 drop recoveries into message-sized multi-range
   `SUBSCRIBE`s and bound drop-driven concurrency without serializing ordinary
   fills:**
   - Never merge disjoint dropped runs across undropped gaps: keep each dropped
     run exact so undropped groups (such as even groups `2, 4, 6` when `1, 3, 5`
     drop) are never re-requested or masked out of the main subscription's ask.
   - On lite-07 (`hasRanges(version)`), extend `#recover`
     (`js/net/src/lite/subscriber.ts:2643`) and `RecoveryHandle`
     (`js/net/src/lite/fills.ts:84`) to accept a batch of disjoint
     `(run, maxAge)` entries packed into a single lite-07 `SUBSCRIBE.ranges`
     array up to `MAX_MESSAGE_SIZE` (reusing `fit.ts` range-sizing math). Track
     per-batch coverage and `refused`/`released` runs cleanly across the batch.
     Packing each poll's pending drops into message-sized multi-range
     `SUBSCRIBE`s collapses a burst of N disjoint drops into
     `ceil(encoded_bytes / MAX_MESSAGE_SIZE)` subscriptions instead of N+1.
   - Leave ordinary `#perRun` fills (pre-lite-07 sessions and finished lite-07
     feeds after `finishFeed`, `js/net/src/lite/fills.ts:189,204-206,359-361`)
     concurrent so independent readers never stall behind one slow group.
   - To also bound a hostile publisher that trickles drops across many separate
     writes, cap only **drop-driven** concurrent recoveries (not ordinary
     `#perRun` fills) at a small bound > 1 (e.g. 4 concurrent drop-recovery
     subscriptions, preserving multi-recovery overlap as in
     `js/net/src/lite/fills.test.ts:654` while preventing unbounded concurrent
     streams). Keep excess drop-driven runs queued in `#toRecover` (pruning any
     queued runs no held fill still owes on poll, while keeping them out of the
     main subscription's ask until recovered or refused), launching the next
     batch as soon as a slot frees.
2. **Make `RangeFills.poll` linear and incremental:** replace the O(N^2)
   per-poll nested loops in `js/net/src/lite/fills.ts:223,258,279,573`
   (`refuse`, `poll`, `#cover`, `waiting`, `ask.groups`, `#refused` trimming,
   and `this.#recovering.reduce((runs, run) => removeRun(...), groups)`) with
   linear two-pointer sorted-run union, difference, and intersection passes,
   avoiding repeated `insertRun`/`removeRun` splicing and full `#cover`
   rebuilds when recovery coverage has not changed.
3. **Measure and bound Rust `RangeFills`:** run the same disjoint
   `SUBSCRIBE_DROP` burst against Rust `rs/moq-net/src/lite/subscriber/fills.rs`
   (`:126,456,463`). Because `self.recover` currently spawns one `Recovery::new`
   per run into `recoveries: Vec<Recovery>`, apply the same message-sized
   multi-range lite-07 drop batching and bounded drop-driven concurrency (still
   leaving ordinary `per_run` fills concurrent) in Rust if it exhibits
   unbounded recovery fan-out or superlinear poll cost.
4. **Add swept drop-count benchmarks and regression tests:** add a rerunnable
   benchmark under `js/net/bench/` (separate from `js/net/bench/subscribe-drop.ts`,
   which benchmarks publisher-side send failures) sweeping drop count inside a
   waiting reader's range (e.g. 64, 250, 500, 1,000, 4,096 alternating drops)
   and reporting elapsed time and recovery subscription count, plus a matching
   Rust benchmark if Rust changes. Add adversarial and regression unit tests
   asserting:
   - bounded concurrent recovery subscriptions and prompt settlement for both a
     single-write burst and trickled multi-write bursts of alternating
     `SUBSCRIBE_DROP`s;
   - undropped groups between alternating drops (`2, 4, 6` when `1, 3, 5` drop)
     are never requested on the recovery subscription or removed from the main
     subscription's ask;
   - ordinary `#perRun` fills (pre-lite-07 and post-`finishFeed`) remain
     concurrent when one fill is slow;
   - queued drops exceeding one `MAX_MESSAGE_SIZE` recovery batch drain cleanly
     across waves and cancel when the reader closes.
5. **Verify:** run `js/net` tests, `moq-net` tests (if Rust changed),
   `just test interop --all` (since multi-range recovery exercises lite-07 wire
   handling), and `just ci`.

Public API: none. Wire: none (uses existing lite-07 `SUBSCRIBE.ranges` array).

## Closes

- [#13111](https://github.com/moq-dev/moq/issues/13111)

## Related

- [moq-dev/moq#13106](https://github.com/moq-dev/moq/pull/13106) - related `SUBSCRIBE_SKIP` scaling quest (`#13102`) targeting `#askFills`, not `RangeFills.poll` or recovery fan-out
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - retires hand-written `js/net` in `0.23`, too late for a `0.22` viewer freeze DoS
