# [S] Eliminate spurious Stream(Old) resets on clean snapshot rollovers

## Goal

Eliminate spurious `Stream(Old)` resets and `"snapshot group lost"` warnings on clean `moq-json` snapshot group rollovers by finishing the previous group before appending its successor in Rust and JS snapshot producers, and by skipping stale `Old` resets in `moq-net`'s `GroupState::Closed` once all payload bytes are acknowledged and only the FIN is in flight.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11152](https://github.com/moq-dev/moq/issues/11152). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped code (Rust and JS parity).

Verified state on `main`:
- `rs/moq-json/src/snapshot/consumer.rs:36, 69-76` subscribes with `Start::Live { min: Some(Duration::ZERO), max: Some(Duration::ZERO) }`.
- `Rolling::write_keyframe` (`rs/moq-json/src/state.rs:232-244`) calls `self.track.append_group(Frame::new(timestamp, payload))?` before `previous.finish()` (`state.rs:239-240`); `js/json/src/snapshot/producer.ts:148-153` uses the same order.
- Because group N+1 already exists when group N finishes, N is immediately expired (`max = 0`) when `GroupServe` calls `writer.finish()` (`rs/moq-net/src/lite/publisher.rs:7366`) and enters `GroupState::Closed` (`publisher.rs:7382-7400`).
- While waiting for FIN ACK (`writer.poll_closed` returning `Pending`), `self.group.poll_expired(waiter)` (`publisher.rs:7389`) returns `true` (`rs/moq-net/src/model/group.rs:4886-4888, 4923-4936` expires even a fully-read group), causing `GroupServe` to abort with `Error::Stream(StreamError::Old)` (`publisher.rs:7396`). The resulting `RESET_STREAM(Old)` races the FIN, so `rs/moq-json/src/snapshot/consumer.rs:175-179` logs `WARN snapshot group lost; waiting for a newer one` on every 256-update rollover even on lossless loopback.
- Matching `StreamError::Old` in `moq-json` consumer to silence the warning would violate `AGENTS.md` ("Never match on errors").

Implementation guidance:
- Reorder `Rolling::write_keyframe` (`rs/moq-json/src/state.rs:232-244`) and `js/json/src/snapshot/producer.ts:148-153` to validate timestamp/size first (preserving the rejection guarantee at `state.rs:229-231` when validation fails), then finish `previous`, then append the new keyframe group. This eliminates the deterministic 0-RTT race.
- In `rs/moq-net/src/lite/publisher.rs:7382-7400` (`GroupState::Closed`), keep the deliberate stale reset (`#4332`) when unacked payload bytes remain in the send window, but skip resetting with `Old` when all payload bytes are already acknowledged and only the bare FIN is unacked (zero send-window cost, fixing non-zero RTT rollovers as well). Check whether `js/net/src/lite/publisher.ts:3317-3324` needs matching handling where transport exposes acked state.
- Add regression tests in `rs/moq-json` (verifying a 256+ update rollover over a live snapshot consumer completes without `Stream(Old)` or `"snapshot group lost"` warnings, including with non-zero RTT / simulated delivery delay) and in `rs/moq-net` for `GroupState::Closed` FIN-only expiry.

Public API: none. Wire: none.

## Closes

- [#11152](https://github.com/moq-dev/moq/issues/11152)
