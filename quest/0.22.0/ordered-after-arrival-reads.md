# [S] Start Rust Ordered past groups already delivered by arrival reads

## Goal

Converting a Rust `moq-net` `track::Subscriber` to `Ordered` after arrival reads starts past already-delivered groups instead of reporting them as `Item::Gap`, preserving the infallible `Subscriber::ordered(self) -> Ordered` signature, with regression tests covering the conversion boundary.

Non-goals: changing `Subscriber::ordered`'s signature or mirroring conversion in JS (`@moq/net` already rejects `ordered()` after `recvGroup()`).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12301](https://github.com/moq-dev/moq/issues/12301)): ✅ fix Rust `Subscriber::ordered()` in `0.22.0` so converting after arrival reads starts past already-delivered groups instead of reporting them as `Item::Gap`, preserving infallible `ordered(self) -> Ordered` (rejected: `0.23` breaking fallible API matching JS, Close).

Repro (`rs/moq-net/src/model/resume/test.rs`): subscribe at `Start::LATEST`, write and arrival-read groups 10 and 11, convert via `sub.ordered()`, drop group 12, write group 13. Today `Ordered` reports `gap 10..12`, `gap 12..13`, `group 13` even though 10 and 11 were already delivered.

Approach:
- Update `Subscriber::ordered` (`rs/moq-net/src/model/track/subscriber.rs:1191`) and `Ordered` (`rs/moq-net/src/model/track/ordered.rs`) for both `Inner::Plain` and `Inner::Resume` so the ordered cursor advances its starting position past groups already delivered in arrival order (without emitting spurious gaps for delivered groups and without going backwards over folded history).
- Add regression tests in both plain-track and resume suites covering conversion after sequential arrival reads, out-of-order arrival reads, and gaps immediately following the conversion boundary.
- Note non-blocking overlap with open PR #12267 (`rs/moq-net/src/model/track/{subscriber,ordered}.rs`).

Public API: none (preserves infallible `Subscriber::ordered(self) -> Ordered`). Wire: none.

## Closes

- [#12301](https://github.com/moq-dev/moq/issues/12301)
