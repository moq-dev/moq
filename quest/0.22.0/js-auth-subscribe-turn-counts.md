# [S] Replace event-loop turn counts in JS auth and subscription priority tests

## Goal

`js/net/src/auth.test.ts` and `js/net/src/subscribe_priority.test.ts` await explicit fake-peer events instead of counting fixed event-loop turns (`settles` 50-turn loops, fixed 10-turn negative-assertion loops, and the 20-turn drain loop), keeping genuine microtask-gap simulation sweeps intact and proving each rewritten assertion stays pending when delivery is delayed and fails on a wrong result.

## Plan

Test-harness hygiene follow-up to [moq-dev/moq#11287](https://github.com/moq-dev/moq/pull/11287) and [moq-dev/moq#11299](https://github.com/moq-dev/moq/pull/11299) using the same `Promise.withResolvers<void>()` fake-peer signaling pattern:

- `js/net/src/auth.test.ts`: remove `settles` (50-turn `yieldNow()` loop) and replace all 18 call sites plus the fixed 10-turn negative-assertion loops with explicit `Promise.withResolvers<void>()` hooks or direct awaits on the fake peer / auth wire (`setupAnswered()`, `ready`, `console.warn`/`console.debug` spies, GOAWAY drain, and `LiteAuthWire.prototype.grant` spies). Keep the intentional microtask-gap sweeps (`for (let i = 0; i < gap; i++) await Promise.resolve()`).
- `js/net/src/subscribe_priority.test.ts`: replace the 20-turn `yieldNow()` drain loop in `%s ends a subscription mid-update without a torn message` with a fake-peer signal on the wrapped bidirectional stream (`lateAcks()` already wraps `pair.client.createBidirectionalStream`) so the test observes the subscriber actually draining every written message before asserting `expect(closed).toBeUndefined()`.
- Verify during development that holding back fake-peer delivery leaves each rewritten assertion pending until released, and that a broken variant still fails.

Public API: none. Wire: none.

## Closes

- [#11403](https://github.com/moq-dev/moq/issues/11403)
