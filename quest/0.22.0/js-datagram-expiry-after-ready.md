# [XS] Drop expired datagrams after awaiting writer.ready in @moq/net publishers

## Goal

`@moq/net`'s Lite and IETF datagram publishers drop any datagram whose age exceeds `MAX_AGE` (20 ms) after awaiting WebTransport's `writer.ready` so backpressure on a shared or single datagram writer never sends expired datagrams ahead of fresher ones.

Non-goals: removing `writer.ready` backpressure (which risks unbounded buffering, as decided when closing [moq-dev/moq#10639](https://github.com/moq-dev/moq/issues/10639)).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10835](https://github.com/moq-dev/moq/issues/10835).

Root cause verified on `main`: `js/net/src/lite/publisher.ts:3055-3090` (`#runDatagrams`) and `js/net/src/ietf/publisher.ts:1249-1279` (`#sendDatagrams`) call `hooks.recvDatagramWire(...)` before `await race([writer.ready, left])`, and then call `writer.write(body)` without re-checking whether the datagram expired during the `writer.ready` wait. Note that in Lite, one datagram `writer` is shared across subscriptions (`lite/publisher.ts:3077`), so simply awaiting `writer.ready` *before* `recvDatagramWire` is insufficient: another subscription can backpressure the shared writer while `#runDatagrams` sits idle in `recvDatagramWire`.

Steps:
- Retain the send-side `await race([writer.ready, left])` after `recvDatagramWire` (so shared-writer backpressure is always respected right before `write()`).
- Carry each datagram's original enqueue timestamp (`written` from `js/net/src/datagram.ts`) out of `recvDatagramWire` (or expose an `expired(written, now)` check using `MAX_AGE = 20 ms`), and skip `writer.write(body)` whenever the datagram expired before `writer.ready` resolved, in both Lite and IETF publishers.
- Add unit tests in `js/net` for both Lite and IETF proving a datagram that ages past 20 ms while awaiting `writer.ready` is dropped rather than written, including a shared-writer backpressure case for Lite.

Public API: none. Wire: none.

## Closes

- [#10835](https://github.com/moq-dev/moq/issues/10835)
