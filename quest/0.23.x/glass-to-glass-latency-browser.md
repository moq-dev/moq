# [M] Measure and gate browser glass-to-glass latency in bench/browser

## Goal

Extend `bench/browser`'s `media` scenario ([`bench/browser/page/media.ts`](/bench/browser/page/media.ts), which already embeds a bit-strip painted frame-ID probe in its `probed` pass) to report a stage-by-stage glass-to-glass latency breakdown (`@moq/publish` -> `moq-relay` -> `@moq/watch`) for both `delay = 0` (instant) and `delay = 100 ms` modes under clean loopback and `moq-shaper` bufferbloat, cut the top measured avoidable browser pipeline floor overheads, and wire weekly report-only trend tracking plus a generous smoke sanity ceiling into `bench/browser` and `bench/weekly`.

Non-goals: building a new standalone browser harness (extend `bench/browser` directly); native playback latency (split into [glass-to-glass-latency-native.md](/quest/0.23.x/glass-to-glass-latency-native.md)); adding random packet-loss impairment (use `moq-shaper` bufferbloat per `AGENTS.md`); breaking public APIs or wire formats.

## Plan

Planned 2027-01-01 (maintainer, `/quest-plan` vision backlog audit) to back `VISION.md`'s *"push browser and native playback to hardware-floor glass-to-glass latency"* bet with stage-by-stage measurements and a regression gate.

### Steps

1. **Stage-by-stage browser breakdown (`bench/browser/`):**
   - Extend `bench/browser/page/media.ts`'s `probed` pass to record per-stage p50/p95/p99 latencies across `canvas capture -> WebCodecs encode output -> WebTransport frame write -> relay delivery -> @moq/watch receive/jitter -> WebCodecs decode output -> painted canvas present` for both `delay = 0` (instant) and `delay = 100 ms` modes.
   - Add a `moq-shaper` bufferbloat-shaped relay row beside clean loopback so standing queuing delay and steady-state pipeline floor are separated cleanly.
2. **Cut measured avoidable pipeline floor & wire trend/sanity checks:**
   - **Physics floor (60 fps = 16.67 ms/frame)**: on clean loopback in `delay = 0` (instant) mode, theoretical hardware floor is `capture (~1–2 ms) + WebCodecs zero-latency encode (~4–8 ms) + 0.5 RTT (<1 ms loopback) + WebCodecs decode (~2–4 ms) + vsync present (0–16.67 ms, ~8.3 ms mean)` ≈ **15–25 ms p50** (<2 frame periods, `<33 ms` p50 ceiling). Iterate until measured `delay = 0` loopback p50 approaches this stage-by-stage floor rather than stopping at the first improvement.
   - Eliminate measured avoidable frame-period stalls uncovered by the breakdown (such as extra decoder-queue buffering, double-buffered canvas present hops, or redundant instant-mode jitter floors) with paired before/after numbers (`just bench-browser origin/main --scenarios media`).
   - Surface the glass-to-glass stage percentiles in `bench/weekly` report-only trend tracking, keep a generous sanity ceiling in `--smoke` that catches multi-frame regressions without flaking on shared hosts, and run `just bench-browser --smoke --scenarios media`, `just check`, and `just ci`.

Public API: none (benchmark instrumentation and internal browser playout floor fixes). Wire: none.

## Related

- [Measure and gate native glass-to-glass latency in moq-cli and moq-watch](/quest/0.23.x/glass-to-glass-latency-native.md) - native playback counterpart
- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.23.x/browser-shared-audio-mixer.md) - cuts browser audio playback floor
- [Batch browser audio capture worklet transfers and move VAD/framing off main](/quest/0.23.x/browser-capture-audio-worklet.md) - cuts browser audio capture floor
- [Build browser Latency & Pull-on-Demand Lab, zero-Nix Docker Compose demo, and meet.html polish](/quest/0.23.x/web-latency-lab-and-compose.md) - interactive browser lab sharing the bit-strip probe
- [Spike: unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - unified playout clock driving browser and native pipelines
