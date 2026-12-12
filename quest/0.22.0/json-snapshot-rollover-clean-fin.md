# [S] Eliminate spurious Stream(Old) resets on clean snapshot rollovers

## Goal

Eliminate spurious `Stream(Old)` resets and `"snapshot group lost"` warnings on clean `moq-json` snapshot group rollovers by skipping stale `Old` resets in `moq-net`'s `GroupState::Closed` once all payload bytes of the finished group have been acknowledged and only the FIN is outstanding (preserving the existing `moq-json` append order and keeping stale-payload resets when unacked payload bytes remain).

## Plan

Imported 2026-12-08 from [moq-dev/moq#11152](https://github.com/moq-dev/moq/issues/11152). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped code.

Verified state on `main`:
- `rs/moq-json/src/snapshot/consumer.rs:36, 69-76` subscribes with `Start::Live { min: Some(Duration::ZERO), max: Some(Duration::ZERO) }`.
- `Rolling::write_keyframe` (`rs/moq-json/src/state.rs:232-244`) appends group N+1 and finishes group N synchronously in the same call (so reordering `previous.finish()` before `append_group()` gives the serving task no opportunity to run or receive a FIN ACK between them, and does not solve the expiry race).
- Once group N+1 exists, N is immediately expired (`max = 0`) when `GroupServe` calls `writer.finish()` (`rs/moq-net/src/lite/publisher.rs:7366`) and enters `GroupState::Closed` (`publisher.rs:7382-7400`).
- While waiting for FIN ACK (`writer.poll_closed` returning `Pending`), `self.group.poll_expired(waiter)` (`publisher.rs:7389`) returns `true` (`rs/moq-net/src/model/group.rs:4886-4888, 4923-4936` expires even a fully-read group), causing `GroupServe` to abort with `Error::Stream(StreamError::Old)` (`publisher.rs:7396`). The resulting `RESET_STREAM(Old)` races the FIN, so `rs/moq-json/src/snapshot/consumer.rs:175-179` logs `WARN snapshot group lost; waiting for a newer one` on every 256-update rollover even when all payload bytes were already acknowledged.
- Matching `StreamError::Old` in `moq-json` consumer to silence the warning would violate `AGENTS.md` ("Never match on errors").

Implementation guidance:
- Preserve `Rolling::write_keyframe`'s existing append-then-finish order in `rs/moq-json/src/state.rs:232-244` (and `js/json/src/snapshot/producer.ts:148-153`).
- In `rs/moq-net/src/lite/publisher.rs:7382-7400` (`GroupState::Closed`), keep the deliberate stale reset (`#4332`) whenever unacked payload bytes remain in the send window (including if the final delta's payload ACK is still in flight at rollover), and skip resetting with `Old` only once all payload bytes of the group are acknowledged and only the bare FIN is outstanding (zero send-window cost).
- Verify that `Writer` accurately distinguishes "all payload acknowledged, only FIN outstanding" across every transport (`kuic`, WebTransport, and `qmux`/WebSocket), and check whether `js/net/src/lite/publisher.ts:3317-3324` needs matching handling where JS transports expose acked state.
- Add regression tests in `rs/moq-net` for `GroupState::Closed` expiry with payload acked / FIN outstanding (no `Stream(Old)` reset) vs payload still unacked (still resets with `Old`), plus a `rs/moq-json` live snapshot rollover test verifying clean EOF with no `"snapshot group lost"` warning when all delta payload bytes are acknowledged before rollover.

Public API: none. Wire: none.

## Closes

- [#11152](https://github.com/moq-dev/moq/issues/11152)
