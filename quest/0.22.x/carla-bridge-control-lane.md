# [S] Separate CARLA bridge control lane, disconnect before destroy, and shrink frame queue

## Goal

Keep `demo/carla/bridge` control events (`Hello`, `Config`, `Error`) non-blocking ahead of video frames, disconnect the worker's bridge socket before `world.destroy()`, and shrink the video frame queue to a few frames per rendition so transient worker stalls drop to the next IDR instead of buffering seconds of stale teleoperation video or deadlocking teardown.

## Plan

Decided 2026-12-25 (maintainer): ✅ give control events (`Hello`, `Config`, `Error`) their own bounded lane sent ahead of video frames (closing the connection if that lane fills, keeping `Config` ahead of frames since `bridge.py` treats the reverse as fatal), disconnect the bridge before `world.destroy()`, and shrink the frame queue to a few frames per rendition keeping existing resume-at-IDR behavior (rejected: drop-oldest frames or closing [#14097](https://github.com/moq-dev/moq/issues/14097)).

Triage of [#14097](https://github.com/moq-dev/moq/issues/14097) verified 2 of 5 claims on `main` and dropped 3:
- **Kept (teardown deadlock)**: `demo/carla/sim/moq_carla_sim/main.py:270-280` calls `session.stop_video()` (which only buffers `CLOSE` via `self._writer.write()` in `demo/carla/sim/moq_carla_sim/bridge.py:231-233`) and then runs synchronous blocking `world.destroy()` (`main.py:276`) before `events.cancel()` and `bridge.disconnect()` (`main.py:278-280`). While Python blocks inside CARLA's `sensor.destroy()` RPC and stops draining the socket, `Output::send` (`demo/carla/bridge/src/server.rs:61-65`) blocks on the same `sync_channel(OUTPUT_DEPTH)` (`server.rs:100`) shared with video frames when sending `Event::Config` (`stream.rs:433-441`), `Event::Error` (`stream.rs:455-461`, `server.rs:138-144`), or `Event::Hello` (`server.rs:200`), while `Source::drop` (`demo/carla/bridge/src/source.rs:339-348`) waits on `settled.wait` (`source.rs:346-348`) for that stream thread.
- **Kept (oversized shared frame queue)**: `OUTPUT_DEPTH = 128` (`demo/carla/bridge/src/server.rs:21-24`) is shared across all trucks and renditions ("about two seconds of two renditions at 30 fps"), delaying `Sent::Full` and IDR resync under teleoperation stalls.
- **Dropped (parking race)**: fixed in [moq-dev/carla#11](https://github.com/moq-dev/carla/pull/11).
- **Dropped (world-reload timestamp stall)**: no supported world-reload trigger exists in this worker.
- **Dropped (stream thread retention)**: `Shared::stream` (`demo/carla/bridge/src/lib.rs:166-174`) holds one thread per fixed truck stream in `trucks.json`; eviction complexity is not warranted.

1. **Separate bounded control lane (`demo/carla/bridge/src/server.rs`, `demo/carla/bridge/src/stream.rs`)**:
   - Split `Output` (`server.rs:28-75`) into a bounded control lane (`Hello`, `Config`, `Error`) and a bounded video frame lane so control events are never queued behind video frames and never block a stream or reader thread.
   - In `carla-bridge:write` (`server.rs:109-123`, `154-160`), always drain available control events before writing queued video frames so `Event::Config` is never overtaken by `Event::Frame` (which `BridgeStream.publish` at `demo/carla/sim/moq_carla_sim/bridge.py:368-369` treats as fatal).
   - If the control lane fills, shut down and disconnect that worker connection instead of blocking `Output::send`.
2. **Shrink frame queue with existing IDR resync (`demo/carla/bridge/src/server.rs`, `demo/carla/bridge/src/stream.rs`)**:
   - Reduce the video frame queue depth from `OUTPUT_DEPTH = 128` (`server.rs:24`) to a small per-rendition budget (a few frames per active rendition, bounded globally) while keeping `Output::try_send` (`server.rs:49-58`) non-blocking and keeping `Gate` (`stream.rs:612-619`) dropping subsequent packets until the next IDR on `Sent::Full`.
3. **Close the bridge socket before `world.destroy()` (`demo/carla/sim/moq_carla_sim/main.py`, `demo/carla/sim/moq_carla_sim/bridge.py`)**:
   - In `run()`'s teardown (`main.py:269-280`), cancel and await the `events` reader task and actually close the bridge socket **before** calling blocking `world.destroy()`. `Bridge.disconnect()` (`bridge.py:227-229`) only calls `self._writer.close()`, which defers closing the underlying fd to a later event-loop turn, so await `self._writer.wait_closed()` (or shut down the underlying socket with `SHUT_RDWR`) before entering synchronous `world.destroy()` so the bridge peer observes EOF before actor destruction starts.
4. **Tests**:
   - CPU-testable Rust unit tests in `demo/carla/bridge` (reusing the `/dev/null` slot pattern in `demo/carla/bridge/src/source.rs:450-534` and socket tests in `demo/carla/bridge/src/server.rs:285-323`) verifying:
     - control events (`Config`, `Error`) are delivered ahead of queued video frames and `Config` always precedes `Frame` for a stream;
     - a full control lane closes the connection instead of blocking the sender;
     - a full frame queue triggers `Sent::Full` / IDR resync without blocking `Source::drop` during teardown.
   - Python unit test in `demo/carla/sim` over a real Unix socketpair verifying the bridge peer observes EOF before `world.destroy()` runs on both normal shutdown and error unwind (not just mock call order).
   - Real CARLA teardown verification requires a CARLA host.

## Closes

- [#14097](https://github.com/moq-dev/moq/issues/14097)
