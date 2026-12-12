# [S] Open demo/carla NVENC encoders lazily and pause idle 10 Hz telemetry

## Goal

`demo/carla/bridge` opens its NVENC encoders lazily on nonzero subscriber demand and drops them when demand returns to zero (while keeping catalog SPS/PPS advertised), and `demo/carla/sim` pauses its 10 Hz status telemetry loop while the world is parked, so an idle CARLA demo holds zero NVENC sessions.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10946](https://github.com/moq-dev/moq/issues/10946)):
- ✅ Plan rescoped to lazy NVENC open/close on demand plus pausing idle 10 Hz telemetry in `0.22.x-later` (rejected: also stopping/starting the `CarlaUE4` podman container after an idle timeout for 5.5 GiB VRAM at 15-30 s cold-start cost; closing and leaving the 4 idle NVENC sessions holding GPU CI slots).

Implementation guidance:
- World/clock/camera parking is already implemented on `main` (`demo/carla/sim/moq_carla_sim/world.py`, `runtime.py`, `demo/carla/bridge/src/stream.rs:311-337`), leaving two real idle-resource bugs:
  1. **4 leaked NVENC sessions while idle (`demo/carla/bridge/src/stream.rs:346-358,496-511`)**: `Work::Open` -> `Encoding::open` currently constructs `Encoder::new(&config)` for every rendition of every truck at worker startup (2 renditions x 2 trucks = 4 NVENC sessions) and never drops them when `demand == 0`, contradicting `demo/carla/README.md:164` and starving GPU CI tests (e.g. [moq-dev/moq#10974](https://github.com/moq-dev/moq/pull/10974)) against the RTX 3070 Ti's 8-session cap. Probe SPS/PPS at `Open` (or drop the encoder immediately after probing) so catalog tracks remain advertised, open the `Encoder` lazily when `demand` transitions `0 -> >0`, and drop it when `demand` returns to `0`.
  2. **Idle 10 Hz telemetry loop (`demo/carla/sim/moq_carla_sim/runtime.py:249-273`)**: `_publish_telemetry` runs every `0.1 s` even while `not self._clock.running`, calling `self._truck.telemetry()` and publishing to the broadcast with zero subscribers. Pause telemetry publishing while the clock is parked (waking when status demand or a driver holds the clock).
- Add unit tests verifying encoder open/drop transitions on `0 -> 1 -> 0` demand and paused telemetry when the clock is parked.

Public API: none (internal `demo/carla`). Wire: none.

## Closes

- [#10946](https://github.com/moq-dev/moq/issues/10946)
