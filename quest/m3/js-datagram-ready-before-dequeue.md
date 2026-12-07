# [XS] Await writer.ready before dequeuing in @moq/net datagram publishers

## Goal

`@moq/net`'s Lite and IETF datagram publishers await `writer.ready` before dequeuing from the track so datagrams that expire past 20 ms during WebTransport backpressure are dropped in `datagram.ts` rather than sent stale.

Non-goals: removing `writer.ready` backpressure (which risks unbounded buffering, as decided when closing [moq-dev/moq#10639](https://github.com/moq-dev/moq/issues/10639)).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10835](https://github.com/moq-dev/moq/issues/10835).

Root cause verified on `main`: `js/net/src/lite/publisher.ts:3055-3090` (`#runDatagrams`) and `js/net/src/ietf/publisher.ts:1249-1279` (`#sendDatagrams`) call `hooks.recvDatagramWire(...)` before `await race([writer.ready, left])`, so a datagram sitting in flight while `writer.ready` blocks for >20 ms is sent after expiry.

Approach:
- Move `await race([writer.ready, left])` *before* `hooks.recvDatagramWire(...)` in both Lite and IETF datagram publisher loops (simpler than storing dequeue timestamps: backpressure keeps queued datagrams in `js/net/src/datagram.ts`'s ring buffer, where `#next()` already drops items past `MAX_AGE = 20 ms`). Check shutdown/close ordering if the track closes while `writer.ready` is pending.
- Add unit tests in `js/net` for both Lite and IETF showing that a datagram enqueued while `writer.ready` is blocked past 20 ms is dropped rather than written once `writer.ready` resolves.

Public API: none. Wire: none.

## Closes

- [#10835](https://github.com/moq-dev/moq/issues/10835)
