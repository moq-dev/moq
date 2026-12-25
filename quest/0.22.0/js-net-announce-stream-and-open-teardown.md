# [S] Guard AnnounceStream open stall, bound outbox, and drain open.ts on close

## Goal

A peer withholding unidirectional `MAX_STREAMS` credit or churning announcements cannot hang `AnnounceStream` or grow its queue without bound, and closing a `js/net` session immediately settles all waiting stream opens and releases spare streams.

## Plan

Verified state on `main`:
- `js/net/src/lite/announce_stream.ts:61-68`: `AnnounceStream.#open()` awaits `Writer.open(this.#quic, ...)` outside `#progress()` (which enforces the 10 s `STALL` deadline). If a peer withholds uni stream credit, opening the Announce Stream hangs indefinitely without tripping `this.broken`.
- `js/net/src/lite/announce_stream.ts:89-95`: `send()` unconditionally chains every message onto `this.#tail` with no queue bound or coalescing, growing closures and payloads unboundedly under write stalls or announce churn.
- `js/net/src/lite/publisher.ts:1144`: `this.#answering.catch((err) => console.debug("announce stream failed:", err))` swallows unexpected failures from `Answer.#run()` instead of propagating to session teardown when `AnnounceStream.broken` was not the trigger.
- `js/net/src/open.ts:122,141-147,343`: when a cancelled open's in-flight `create*Stream()` resolves, `#admit()` pushes the stream onto `#spare` with no cap, no TTL, and no cleanup on close; on `opener.closed`, `close()` only wakes a `"paused"` retry timer and does not reject `#waiting` entries stuck in `"held"` / `"asking"` or reset `#spare` streams.

Implementation:
- Wrap `Writer.open(...)` inside `#progress()` in `AnnounceStream.#open()` (`js/net/src/lite/announce_stream.ts`) so withheld uni credit triggers `STALL` and marks the stream broken.
- Replace unbounded `#tail` promise chaining in `AnnounceStream` with a bounded/coalescing outbox (failing/breaking the stream if backlogged past its bound rather than allocating unbounded promise chains).
- Escalate unexpected `#answering` errors in `js/net/src/lite/publisher.ts:1144` to session failure instead of swallowing with `console.debug`.
- In `js/net/src/open.ts`:
  - On `opener.closed`, immediately reject every pending waiter in `#waiting` with the close error and reset/abort every stream currently in `#spare`.
  - Cap `#spare` (or immediately reset unused streams admitted for an already-cancelled open when no waiter remains) so peer `MAX_STREAMS` credit is returned promptly instead of held indefinitely.

Verification:
- Deterministic manual-clock tests in `js/net/src/`:
  - Peer withholding uni credit trips `AnnounceStream`'s `STALL` deadline and surfaces the failure.
  - Rapid announce/withdraw churn under a stalled writer stays bounded and fails cleanly past the outbox limit.
  - Closing the transport while `open.ts` is in `"held"` or `"asking"` rejects every waiter in `#waiting` promptly without waiting on a hung `create*Stream()` promise.
  - Cancelling in-flight stream opens does not leak peer stream credit in `#spare`.
- Run `quest gate just js check` and `quest gate just js test`.

Public API: none. Wire: none.

## Related

- [Yield in lite-07 SUBSCRIBE_UPDATE decode loop and coalesce range recomputation](/quest/0.22.0/js-net-subscribe-update-yield.md) - also edits `js/net/src/lite/publisher.ts` (alongside [moq-dev/moq#13741](https://github.com/moq-dev/moq/pull/13741))
