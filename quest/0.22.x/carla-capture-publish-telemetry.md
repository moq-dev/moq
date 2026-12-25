# [S] Log CARLA capture-to-publish latency telemetry

## Goal

Correlate CARLA's `world.tick()` frame counter with encoded `Frame.frame` arrivals on the worker's host monotonic clock and log periodic capture-to-publish latency summaries, without changing the bridge protocol version or the published status schema.

## Plan

Decided 2026-12-25 (maintainer): ✅ track capture→publish latency telemetry as periodic log lines only, with no bridge protocol `VERSION` bump and no status-schema change (rejected: skipping telemetry or bumping protocol `VERSION` to expose `Source::dropped()`).

Items 1 and 2 of [#14099](https://github.com/moq-dev/moq/issues/14099) (inverted `media_pipeline` latency sign and bridge `tracing` subscriber) already landed in [#14116](https://github.com/moq-dev/moq/pull/14116), so landing this quest closes [#14099](https://github.com/moq-dev/moq/issues/14099).

1. **Record tick start times by frame counter (`demo/carla/sim/moq_carla_sim/world.py`)**:
   - `Clock._run` (`world.py:629-631`) already captures `started = time.monotonic()` before `self._world.tick()`, but currently discards the frame counter `world.tick()` returns.
   - Following the same-clock correlation pattern in `demo/carla/sim/moq_carla_sim/benchmark.py:121-124` and `38-40`, record `(frame, started)` in a small thread-safe, bounded correlator shared with the bridge/worker (evicting old entries so unwatched or dropped frames never grow memory unboundedly).
2. **Correlate `Frame.frame` on publish (`demo/carla/sim/moq_carla_sim/bridge.py`)**:
   - `Frame` (`bridge.py:70-79`) already carries CARLA's `frame: int`, which `BridgeStream.publish` (`bridge.py:365-374`) currently ignores.
   - Sample `time.monotonic()` in `BridgeStream.publish` and correlate `frame.frame` with the clock's tick start time. Handle both arrival orders cleanly: the bridge can deliver `Event::Frame` over the Unix socket either **after** `world.tick()` returns or **before** the synchronous `world.tick()` RPC returns to the clock thread. Keep pending unmatched publish timestamps bounded as well.
   - Multiple renditions (e.g. `sd` and `hd`) share the same CARLA `frame` counter, so keep the tick start entry readable by all renditions until evicted rather than popping it on the first rendition.
3. **Emit periodic log lines (`demo/carla/sim/moq_carla_sim/runtime.py`)**:
   - Report per-rendition capture→publish latency (e.g. mean, p95, max in ms) periodically alongside `TruckSession._report_video` (`runtime.py:188-206`, every `REPORT_INTERVAL = 10.0` s at `runtime.py:32`), resetting samples each interval and logging only when frames were published.
   - Keep `bridge.py`'s `VERSION = 1` (`bridge.py:25`) and `Status` / `status_payload` (`runtime.py:304-319`) unchanged.
4. **Tests**:
   - CPU-testable Python unit tests in `demo/carla/sim` covering:
     - `world.tick()` returning before `BridgeStream.publish(frame)`,
     - `BridgeStream.publish(frame)` arriving before `world.tick()` returns,
     - multiple renditions correlating against the same `frame` counter,
     - bounded eviction of unmatched frames and periodic summary formatting/reset.
   - Real end-to-end latency numbers require a CARLA + GPU host.

## Closes

- [#14099](https://github.com/moq-dev/moq/issues/14099)
