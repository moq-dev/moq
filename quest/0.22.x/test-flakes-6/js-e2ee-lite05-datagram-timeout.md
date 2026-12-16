# [S] Fix intermittent 5 s timeout in js/e2ee moq-lite-05 datagram roundtrip test

## Goal

Reproduce the 5 s timeout in `js/e2ee/src/transport.test.ts` (`moq-lite-05: datagrams roundtrip encrypted`), determine whether it is 20 ms `MAX_AGE` host-clock expiry or a `@moq/net` lite-05 datagram ordering race, fix the root cause, and cover it deterministically.

## Plan

Observed during local `just ci origin/main` on [moq-dev/moq#11914](https://github.com/moq-dev/moq/pull/11914): `js/e2ee/src/transport.test.ts:140-180` (`moq-lite-05: datagrams roundtrip encrypted`) timed out at 5,000 ms after logging `subscribe ok` (the other 66 tests passed, and a follow-up `quest test --only js-test --unit @moq/e2ee` passed all 67 tests in 621 ms).

Steps:
- Trace which await stalled (`consumer.info()`, `audio.priority.changed()`, `audio.write(...)`, or `consumer.recv()`) under a slowed/delayed host or paused clock.
- Determine first whether `@moq/net` itself has a lite-05 datagram ordering or registration race (which affects all `@moq/net` consumers and must be fixed in `js/net` with a deterministic paused-clock regression).
- If the failure is purely `js/e2ee` test-side host-clock `MAX_AGE` expiry around `audio.write({ timestamp: ms(20), ... })`, keep the test-only fix minimal (for example, freezing `@moq/clock` around datagram creation/receipt), because `/quest/0.23/delete-e2ee.md` deletes `js/e2ee` in `0.23`.

Public API: none. Wire: none.

## Related

- [Delete moq-e2ee, js/e2ee, and the E2EE draft](/quest/0.23/delete-e2ee.md) - removes `js/e2ee` in `0.23`, so keep test-only fixes in `js/e2ee` minimal while investigating `@moq/net`

## Closes

- [#12070](https://github.com/moq-dev/moq/issues/12070)
