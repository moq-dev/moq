# [M] Withhold aborted live groups in @moq/net recvGroup without breaking resume recovery

## Goal

`@moq/net` `recvGroup()` never hands out a live group that was aborted before the read took it (matching Rust `moq-net` and `#10112`'s contract), while keeping route-resume recovery working cleanly across all `resume.test.ts` scenarios.

Non-goals: changing `moq-lite` wire formats or public `@moq/net` APIs.

## Plan

Found by retroactive review of [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) in [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288), tracked in [moq-dev/moq#10216](https://github.com/moq-dev/moq/issues/10216).

Today `Producer.#publish`'s `hooks.onGroupAbort` (`js/net/src/track.ts`) calls `this.#withhold(entry)` only when `fetched` is true; a live group aborted with `Cancel` stays in existing sinks' queues and is returned by `recvGroup()` only to fail with `Cancel`. Naively withholding all non-evicted aborts breaks ~20 existing JS resume tests that rely on taking the failed group to trigger recovery.

Steps:
- Update `js/net/src/resume.ts` so recovery for an aborted live copy continues through track/drop signals without requiring `recvGroup()` to hand out the aborted group.
- Withhold aborted live groups in `js/net/src/track.ts` (matching Rust `moq-net` and updating `js/net/src/group.ts`'s `abort()` doc).
- Verify all `js/net` tests pass and add a direct regression test confirming `recvGroup()` skips a live group aborted before it was taken.

Public API: none. Wire: none.

## Related

- [Fix four @moq/net and moq-net skip/abort parity gaps from #10112 review](/quest/0.22.0/js-skip-abort-parity.md) - sibling `#10112` parity fixes
- [JS route resume](/quest/m4/js-route-resume.md) - frame-level resume on switch

## Closes

- [#10216](https://github.com/moq-dev/moq/issues/10216)
