# [M] Bound JS Tail.#dropped by active ranges and end every dropped runGroup stream with its verdict

## Goal

In `@moq/net`, `Tail.#dropped` retains drop ranges covering live/owed spans instead of blindly evicting oldest entries via FIFO at 4096 (so a delayed stream whose reset a browser lost never hangs `settle()` forever), a drop (final or `OLD`) ends its subscription's own `runGroup` stream and producer with its verdict instead of leaking an open reader task or hanging frame readers, a late GROUP header never reopens a final drop, and a code-less Firefox reset takes the matching drop's verdict.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ track both non-breaking JS subscriber fixes in `m3`.

Caused by [moq-dev/moq#9740](https://github.com/moq-dev/moq/pull/9740) (5 rounds, 3 decisions taken while away, including an unfiled Follow-up for leaked `runGroup` streams).

1. **Range-bounded `Tail.#dropped` (`js/net/src/tail.ts:145-149`):**
   - `while (this.#dropped.length > MAX_RUNS) this.#dropped.shift();` can evict an older drop range on a long-lived subscription before a delayed stream arrives; with the grace timer removed (`tail.ts:191-215`), if Chromium loses that stream's reset, `tail.dropped(group.key)` returns `false` and `settle()` hangs forever.
   - Prune `#dropped` strictly against the lowest live/owed range span rather than blind FIFO, and bound hostile peers cleanly.
2. **Stop `runGroup` on final drop (`js/net/src/lite/subscriber.ts:3721-3725`):**
   - When a final drop (not `OLD` or `SKIP`) arrives for an open group stream whose reset the browser lost, call `stream.stop` so the reader task does not leak until session close.

Added 2026-11-29 by the retroactive reviews of PRs merged under quest `v0.27.0` to `v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), verified against main at `c77db46fb6`. The fixing PR also lists these originating PRs under `## Caused by` (found by reviewer):

3. **An `OLD` drop leaves the stream and its producer open (`js/net/src/lite/subscriber.ts:3767-3769`):**
   - `#dropped` only calls `counted.done()`, which takes the stream off the held set (`js/net/src/tail.ts:117-125`), so the stall at `subscriber.ts:3727` never fires and the group's producer stays open (`js/net/src/track.ts:2146-2149`). If the browser lost the reset, frame readers hang on a live track, and since `RangeFills` keeps the range requested while the group arrives (`js/net/src/lite/fills.ts:395-404`), `#finishTail` withholds the FIN (`subscriber.ts:3198`) that the publisher waits for, deadlocking shutdown.
   - Record which reads a drop names and stop each one's stream, aborting the producer with the drop's error, only for this subscription's copy (other copies sharing the group still finish); an `OLD` drop keeps its stale hole so a wider reader can fetch the group.
   - Caused by [moq-dev/moq#9740](https://github.com/moq-dev/moq/pull/9740) and [moq-dev/moq#9743](https://github.com/moq-dev/moq/pull/9743) (found by reviewer).
4. **A late GROUP header reopens a final drop (`js/net/src/lite/subscriber.ts:3711-3716`):**
   - When a final `SUBSCRIBE_DROP` overtakes the header, `runGroup` still calls `receiveGroup`, and `#publish` calls `#undrop` (`js/net/src/track.ts:2799`), erasing the drop; the untracked stream then hangs a partial group on a live track if the browser lost the reset.
   - Keep final drop verdicts coalesced as ranges in `Tail`'s bounded range accounting (a `SUBSCRIBE_DROP` names a half-open span, so per-key state would grow with the timestamp span), and in `runGroup` stop an overtaken stream with that range's error before `receiveGroup`. Once a verdict's proof is retired from that accounting, refuse a late header for its span instead of admitting it.
   - Caused by [moq-dev/moq#9740](https://github.com/moq-dev/moq/pull/9740) (found by reviewer).
5. **A code-less Firefox reset bypasses the drop's verdict (`js/net/src/lite/subscriber.ts:3752-3753`):**
   - On a live subscription, `runGroup` aborts the producer with Firefox's bare `TypeError` at once, and the later `SUBSCRIBE_DROP` cannot replace it (`js/net/src/track.ts:2143`); a bare error is `Retry.Never` (`js/net/src/error.ts:452`), so `Recover.#excuses` (`js/net/src/resume.ts:3102-3105`) never reaches `OLD` recovery for a wider reader. The fill path already waits for the drop (`subscriber.ts:2286-2290`, `:3658-3660`).
   - On lite-07, when the error is neither a `StreamError` nor a `SessionError`, hold the abort on that subscription's reading entry until a drop names the key (abort with its cause) or the subscription closes (abort with the kept error), keyed per subscription so another stream delivering the same group stays usable. Decided 2026-11-29 (maintainer, /quest-run): the hold covers a reset after the GROUP header too: over WebTransport the publisher still sends `SUBSCRIBE_DROP(OLD)` for a group whose header it sent (`drafts/draft-lcurley-moq-lite.md:300`), so the post-header reset also waits for that verdict or the subscription closing (Sol's review finding, fixed as it recommended).
   - Caused by [moq-dev/moq#9743](https://github.com/moq-dev/moq/pull/9743) and [moq-dev/moq#9768](https://github.com/moq-dev/moq/pull/9768) (found by reviewer).

Tests: JS unit tests in `js/net` covering >4096 drops with a live older span, verifying `stream.stop` is called on a final drop without a browser reset, and one regression test each for items 3 to 5 (an `OLD` drop with a lost reset, a final drop overtaking its header, a code-less reset followed by an `OLD` drop, and a decoded GROUP header followed by a code-less reset and then an `OLD` drop, which a wider reader recovers).

Public API: none. Wire: none.
