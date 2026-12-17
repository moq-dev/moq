# [M] Expand audio verification to Firefox QUIC, desktop backends, and soak/failover profiles

## Goal

Stage broader platform and stress coverage after Safari, Bluetooth, and native
A/V verification: add Firefox WebTransport (`moq-shaper`) impaired audio rows,
PipeWire 44.1 kHz playback, macOS CoreAudio and Windows WASAPI playback smoke
tests, 10-minute ±150 ppm clock-drift soak, bufferbloat tail-drop / relay
`max_age` group-eviction profiles, live relay failover audio capture, and
multi-sink `Mixer` stress tests. Non-goals: random UDP packet-loss impairments
(per `AGENTS.md`, use bufferbloat/queue-drop only) or breaking API/wire changes.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`): ✅ stage
broader Firefox, desktop audio backends, failover, and soak coverage behind
Safari/Bluetooth/native A/V verification (rejected: leaving verification
permanently restricted to headless Linux Chromium and PulseAudio null sinks).

Coverage to add:

- **Firefox QUIC (`test/audio-quality/`):** Add Firefox WebTransport impaired rows (`moq-shaper`, Opus 48 kHz) verifying `AudioWorklet` cadence, `getOutputTimestamp()`, and click detector metrics.
- **Native audio backends (`rs/moq-audio`, `.github/workflows/platform.yml`):**
  - Add PipeWire 44.1 kHz playback resampler verification in `moq-audio`'s PipeWire device tests (run through the `test/lib/pipewire.py` daemon wrapper alongside `capture::pipewire::` via `rs/justfile:612`, exercising the anti-aliased sinc resampler).
  - Add macOS CoreAudio and Windows WASAPI playback smoke/continuity tests in `platform.yml` (non-zero audio delivery, callback timestamp monotonicity, clean shutdown/reopen).
  - Add a multi-sink `Mixer` stress test (4–8 simultaneous active stretched speakers, matching `hang.live` / `studio`).
- **Impairment & soak profiles (`test/audio-quality/profiles/`):**
  - **Clock-drift soak:** 10-minute deterministic + live soak with ±150 ppm publisher/device skew, verifying smooth WSOLA absorption with zero clicks and bounded `av_lag_ms`.
  - **Bufferbloat tail-drop & relay eviction:** queuing-until-drop bufferbloat and relay `max_age` group-eviction profiles (no random packet loss, per `AGENTS.md`).
  - **Live relay failover audio capture:** GOAWAY drain and abrupt relay kill during active playback, asserting bounded recovery and zero click outliers.

Public API: none. Wire: none.

## Hosts

- macos - CoreAudio playback smoke check
- windows - WASAPI playback smoke check

## Required

- [Verify Safari/iOS resampling, Bluetooth transitions, and native A/V lip sync](/quest/0.22.x/audio-playout-quality/safari-bt-native-av.md) - stage 1 high-priority platform verification this follows
- [Fix browser audio playout correctness, clicks, and clock lifecycle](/quest/0.22.0/audio-playout-fixes/browser-playout.md) - browser fixes tested under Firefox QUIC, drift, and failover
- [Fix native Rust audio ring, resampler, clicks, backlog, and device bugs](/quest/0.22.0/audio-playout-fixes/native-playout.md) - native resampler and ring fixes tested on PipeWire, CoreAudio, and WASAPI

## Related

- [Move Linux playback onto kodecs-pipewire](/quest/0.22.x/cpal-alsa-runtime.md) - host integration and fallback for PipeWire playback
- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - existing Chromium A/V and native Pulse budgets
