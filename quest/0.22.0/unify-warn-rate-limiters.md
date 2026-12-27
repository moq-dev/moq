# [S] Replace #14407 non-resetting WARN limiters with time-windowed limiters

## Goal

Replace the four non-resetting power-of-two WARN rate limiters added in `#14407` (`ffcf26fcf9`, in `kuic`, `moq-mux`, `moq-rtsp`, and `moq-webrtc`) with O(1) time-windowed rate limiters matching `moq-uring`'s 60 s window (and pass the worker's `now: Instant` in `moq-uring` instead of calling `kio::clock::now()` per malformed packet) so long-running relays and 24/7 ingests recover visibility after a transient error storm instead of going permanently silent.

Non-goals: adding any new public `kio` or cross-crate API in `0.22` (use a small 10-line crate-private helper per crate, keeping zero public API surface changes), changing wire formats, or adding peer-keyed maps (state stays strictly O(1) per site/instance).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` PR `#14553` review): ✅ keep crate-private ~15-line O(1) 60 s time-windowed WARN limiters in each crate with zero new public API on `kio` (rejected: public `kio::RateLimit`; `#[doc(hidden)]` helper in `kio`; reverting `#14407`).

Verified state on `main`:

- `#14407` hand-rolled four power-of-two counters (`n.is_power_of_two()`) that never reset (`rs/kuic/src/connection/qlog.rs:49`, `rs/moq-mux/src/container/ts/import.rs:3167`, `rs/moq-rtsp/src/client.rs:1310`, `rs/moq-webrtc/src/ice/mod.rs:57`). After a single transient burst on a long-lived relay (`QlogStream`) or continuous RTSP/TS/WebRTC pipeline, subsequent incidents are effectively silenced forever.
- `rs/moq-uring/src/udp.rs:673-685` already uses a 60 s time-windowed limiter (strictly better for long-lived services), but calls `kio::clock::now()` on every malformed packet in the `io_uring` hot path instead of reusing worker time and conflates 5 distinct drop reasons into one counter.
- `rs/moq-webrtc/src/ice/agent/model.rs:148` had to add a test reset hack because logging counter state leaked into protocol `Driver` state.

Steps:

1. **Switch the four power-of-two sites to a 10-line crate-private O(1) time-windowed limiter**:
   - Each tracks `last_emit: Option<Instant>` and `suppressed: u64`; emits on the first event and once per 60 s window, returning `Some(suppressed)` when due and resetting `suppressed` to `0` so visibility recovers automatically after a storm ends.
   - Zero heap allocations, O(1) memory, caller supplies `now: Instant` (sans-IO friendly; no new public API on `kio` in `0.22`).
   - Replace the power-of-two structs in `rs/kuic/src/connection/qlog.rs`, `rs/moq-mux/src/container/ts/import.rs`, `rs/moq-rtsp/src/client.rs`, and `rs/moq-webrtc/src/ice/` (keeping logging state out of `ice/agent/model.rs` `Driver` equality/state if feasible).
2. **Tighten `rs/moq-uring/src/udp.rs:673-685`**:
   - Pass the worker loop's `now: Instant` into the 60 s limiter instead of calling `kio::clock::now()` per malformed packet.
3. **Tests**:
   - Update unit tests across all five crates to assert both storm suppression *and* post-quiet-interval recovery (that a fresh failure after the 60 s window logs immediately).

Validation:

- Run `just rs fast kuic`, `just rs fast moq-uring`, `just rs fast moq-mux`, `just rs fast moq-rtsp`, `just rs fast moq-webrtc`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: none. Wire: none.
