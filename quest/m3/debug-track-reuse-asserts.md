# [S] Spike debug-only track-reuse assertions in moq-net

## Goal

Prototype a `#[cfg(debug_assertions)]`-only bounded LRU per local `broadcast::Producer` in `rs/moq-net` that catches accidental track-name reuse with conflicting `track::Info`, writes past a previously declared `finish()` boundary, or restarts from an earlier/conflicting group key with zero release-build memory or CPU overhead, run it across the full workspace test suite (and `moq.pro` if handy) to measure signal vs false positives, and decide whether to keep it or drop it.

Non-goals: enforcing track immutability in release builds, storing full group payloads in memory, blocking legitimate same-content resumption (e.g. timed tracks advancing forward or relays/archives serving identical bytes), or changing public API or wire format.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on track reuse): ✅ keep release builds free of reuse-tracking state (reusing a track name with different content remains a publisher protocol violation that `moq-net` does not spend release bytes/cycles enforcing), and spike a `#[cfg(debug_assertions)]`-only bounded check in `m3` to see whether it catches real footguns (such as [moq-dev/moq.pro#5214](https://github.com/moq-dev/moq.pro/issues/5214)) cleanly without noisy false positives in tests or legitimate archive/relay workloads (rejected: permanent closed-name tombstones in release builds).

Spike plan:
- Add a `#[cfg(debug_assertions)]` bounded LRU (e.g. last 256 closed local tracks per `BroadcastState`, skipped for relayed/received broadcasts) storing only `(track::Info, Option<Position /* finish end */>, Option<(u64 /* last_key */, u64 /* frame0_hash */)>)`.
- On recreating a track name (via `create_track`, `reserve_track`, or `broadcast::Requests`) or appending its first group, `debug_assert!` that:
  1. `track::Info` matches the prior track's immutable info.
  2. No group is created at or past a previously declared `finish()` end.
  3. On `append_group`, either `start > prev_last_key`, or if `start == prev_last_key` (e.g. archive/deterministic replay) frame 0's hash matches `prev_frame0_hash` (note how `create_group` / archive replay of `start < prev_last_key` interacts so archive tests do not false-positive).
- Run the full workspace Rust test suite (and check against `moq.pro`'s test suite if available) to separate real bugs from synthetic unit tests that intentionally reuse track names on one broadcast. Also evaluate whether to emit non-panicking diagnostics (`tracing::error!`) in multi-broadcast hosts vs `debug_assert!` in `cfg(test)` so one misbehaving publisher in a debug build never unwinds unrelated broadcasts.
- If the false-positive rate is low and catches real mistakes cleanly, land it behind `#[cfg(debug_assertions)]` (with a clear diagnostic pointing to `unique_track` or a fresh broadcast `Identity`); otherwise report findings and drop the prototype.

Public API: none. Wire: none.

## Related

- [Delete track and datagram producer abort(err)](https://github.com/moq-dev/moq/pull/10616) - establishes the no-reuse-enforcement rule and removes `abandon()`
- [Keep non-live tracks lookup-able in their broadcast](/quest/0.22.x/non-live-track-retention.md) - sibling `m3` retention work touching `BroadcastState::tracks`
