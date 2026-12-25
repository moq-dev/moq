# [S] Yield in lite-07 SUBSCRIBE_UPDATE decode loop and coalesce range recomputation

## Goal

A busy or hostile lite-07 subscriber streaming rapid `SUBSCRIBE_UPDATE` messages on one bidirectional stream cannot starve the JS event loop on a `js/net` publisher, while keeping relay-aggregated subscriptions with >1,000 ranges working without refusal.

## Plan

Verified state on `main`:
- `LiveRanges.apply()` (`js/net/src/lite/subscribe.ts:955-996`) already bounds serialized range bytes at `MAX_MESSAGE_SIZE` (65,535 bytes), matching Rust's default `Limits::default().ranges == None` (`rs/moq-net/src/session.rs:1699-1705,1738`): a relay subscribing to a JS publisher aggregates the ranges of every viewer behind it (`rs/moq-relay/src/limits.rs:44-46`), so capping ranges by default on `js/net` would break large broadcasts behind relays.
- `SubscriptionControls.#decode` (`js/net/src/lite/publisher.ts:570-600`) loops decoding `SUBSCRIBE_UPDATE` messages without a cooperative `Budget` yield, synchronously calling `apply(update, edit)` on every wire message, which invokes `positionFrames([...requested.values()])` / `positionStops([...requested.values()])` (`js/net/src/lite/publisher.ts:1715-1722`, `js/net/src/lite/subscribe.ts:718-760`), causing an `O(R log R)` BigInt sort per tiny update.

Implementation:
- Add a cooperative `Budget` yield inside `SubscriptionControls.#decode` (`js/net/src/lite/publisher.ts:570`), matching `runDatagrams` and `runUnis`.
- Coalesce `positionFrames`/`positionStops` recomputation so it runs once when pending updates are taken by the subscription loop rather than synchronously on every decoded wire message inside `#decode`.
- Keep `Limits` `@internal` with no default range count cap (relying on `MAX_MESSAGE_SIZE`, matching Rust `moq_net::session::Limits::default()`).
- Merge note: open PR [moq-dev/moq#13741](https://github.com/moq-dev/moq/pull/13741) also edits `js/net/src/lite/publisher.ts`.

Verification:
- Add deterministic unit tests in `js/net/src/lite/` verifying that a back-to-back burst of `SUBSCRIBE_UPDATE` frames yields cooperatively to other tasks and coalesces `positionFrames`/`positionStops` recomputation across batched updates without dropping range state.
- Run `quest gate just js check` and `quest gate just js test`.

Public API: none. Wire: none.

## Related

- [Guard AnnounceStream open stall, bound outbox, and drain open.ts on close](/quest/0.22.0/js-net-announce-stream-and-open-teardown.md) - also edits `js/net/src/lite/publisher.ts` (alongside [moq-dev/moq#13741](https://github.com/moq-dev/moq/pull/13741))
