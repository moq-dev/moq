# [M] Measure and gate native glass-to-glass latency in moq-cli and moq-watch

## Goal

Add a repeatable stage-by-stage native video+audio glass-to-glass latency harness built on `moq import testsrc` -> `moq-relay` -> `moq play --output-video --metrics` (`rs/moq-cli/src/play/args.rs:130-146`, which already emits one `frame` NDJSON record per written picture) under clean loopback and `moq-shaper` bufferbloat, measure and cut the top avoidable native pipeline floor overheads (`encode -> wire -> jitter -> decode -> present`), and wire weekly report-only trend tracking into `bench/weekly`.

Non-goals: modifying `test/native-play/play.py` (which is an Opus audio-only `--video off` failover/switchover test over PulseAudio); browser playback latency (split into [glass-to-glass-latency-browser.md](/quest/0.23.x/glass-to-glass-latency-browser.md)); hardware camera optics; random packet-loss impairment (use `moq-shaper` bufferbloat per `AGENTS.md`); breaking public APIs or wire formats.

## Plan

Planned 2027-01-01 (maintainer, `/quest-plan` vision backlog audit) to back `VISION.md`'s *"push browser and native playback to hardware-floor glass-to-glass latency"* bet on the native stack.

### Steps

1. **Timestamped synthetic source & per-stage native metrics (`rs/moq-cli`, `rs/moq-watch`):**
   - Emit publisher-side per-frame encode/send wall-clock handoff timestamps alongside `moq import testsrc --metrics` (matching the existing `moq play --output-video --metrics` `frame` NDJSON envelope in `rs/moq-cli/src/play/args.rs:130-146`) and wire matching decode-arrival and presentation timestamps on `moq play --output-video --metrics` so both ends share one monotonic host clock on loopback.
   - Add a repeatable `bench/` runner driving `moq import testsrc` -> `moq-relay` -> `moq play --output-video --metrics` for both `delay = 0` (instant) and `delay = 100 ms` modes over clean loopback and `moq-shaper` bufferbloat, reporting p50/p95/p99 latency split across `encode -> wire -> jitter -> decode -> present`.
2. **Cut measured avoidable pipeline floor & wire weekly tracking:**
   - **Physics floor (60 fps = 16.67 ms/frame)**: on clean loopback in `delay = 0` (instant) mode, theoretical hardware floor is `encode (~2–6 ms HW / ~4–10 ms SW) + wire (<1 ms loopback) + jitter (0 ms instant) + decode (~1–4 ms) + present (0–1 frame)` ≈ **5–18 ms p50** without vsync (or `<25 ms` p50 with vsync). Iterate until measured `delay = 0` loopback p50 approaches this stage-by-stage floor rather than stopping at the first win.
   - Fix measured avoidable frame-period buffering uncovered by the stage breakdown in `rs/moq-watch` / `rs/moq-video` / `rs/moq-mux` with paired before/after measurements.
   - Wire native glass-to-glass stage percentiles into `bench/weekly` report-only trends, add a deterministic smoke check verifying metrics emission and sanity bounds, and run `just check` and `just ci`.

Public API: additive optional fields on `moq --metrics` NDJSON records (preserving `schema.version = 1`). Wire: none.

## Related

- [Measure and gate browser glass-to-glass latency in bench/browser](/quest/0.23.x/glass-to-glass-latency-browser.md) - browser playback counterpart
- [Faster-than-real-time WAV pacing, export wav, and per-chunk audio timestamps in moq-cli](/quest/0.23.x/cli-voice-pacing-and-audio-timestamps.md) - complementary per-chunk audio timestamp instrumentation
- [Direct3D11 render import](/quest/0.23.x/render-d3d11.md) - eliminates Windows GPU readback round-trip
- [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - unified playout clock driving browser and native pipelines
