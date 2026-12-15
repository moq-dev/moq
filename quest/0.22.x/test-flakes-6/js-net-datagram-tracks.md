# [S] Fix intermittent timeout in JS lite-07 unanswered datagram track test

## Goal

Reproduce and fix the root cause of the intermittent 5000 ms timeout in `js/net/src/lite/datagram-tracks.test.ts` (`lite-07: an unanswered track's datagrams don't delay another track's last`, around line 690) so it passes deterministically under both isolated and full-package runs without raising timeouts, adding retries, or loosening assertions.

Non-goals: masking the flake with a higher timeout or retry, or weakening the assertion that an unanswered track's datagrams never delay another track's final datagram.

## Plan

Taken from [#11964](https://github.com/moq-dev/moq/issues/11964) (observed during local `just ci` on [#11864](https://github.com/moq-dev/moq/pull/11864) under Bun 1.4.4: 26 drops logged for subscription 1 before timing out at 5000 ms while waiting for 40 sends before finishing track `b`).

Guidance:

1. **Investigate and reproduce first**:
   - Inspect `js/net/src/lite/datagram-tracks.test.ts:690-740`:
     - Line 727 runs a synchronous loop `for (let i = 0; i < 40; i++) a.write(...)` followed by `while (sends.peek() < 40) await sends.changed();` (line 729).
     - Inspect `js/net/src/datagram.ts:93-104` (`State.trim`) and the lite-07 publisher/subscriber datagram forwarding path (`js/net/src/lite/`): check whether synchronous writes on `a` can be evicted by `State.trim` (bounded by `MAX_BYTES` or `MAX_AGE` on the shared datagram buffer) or coalesced/dropped before the publisher's send loop drains all 40 datagrams, leaving `sends.peek() < 40` permanently stuck (or whether a `yieldNow()` / host-clock timer / microtask ordering race stalls `while (sends.peek() < 40)` or `while (((await client.stats()).datagramsUnrouted ?? 0) < 40)`).
   - Reproduce deterministically by slowing only the code under test (e.g. delaying the transport's writable stream or pinning/stepping a `Manual` clock, never loading host CPU).
2. **Fix the root cause**:
   - If the bug is in the test (e.g. assuming all 40 synchronous writes are sent before `trim()` evicts any when the publisher task hasn't polled yet, or relying on host-clock `yieldNow()` progress instead of awaiting events / manual clock), fix the test to drive send progress deterministically while still proving >cap unanswered datagrams drop without delaying `b`'s last datagram.
   - If the bug is in `js/net/src/datagram.ts` or `js/net/src/lite/` (e.g. a real wake loss or stalled send/receive pump under backpressure), fix the production pump and keep a deterministic regression test that fails on the broken variant.
3. **Verify**:
   - Confirm the fix fails on the reproduced broken schedule and passes deterministically under repeated isolated and full `@moq/net` runs without raising the test timeout.

Public API: none. Wire: none.

## Closes

- [#11964](https://github.com/moq-dev/moq/issues/11964)
