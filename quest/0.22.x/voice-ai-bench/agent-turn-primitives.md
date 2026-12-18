# [M] Add mirrored rs/moq-agent and @moq/agent Voice AI turn primitives

## Goal

Introduce modular, mirrored Voice AI turn primitives in Rust (`rs/moq-agent`) and TypeScript (`js/agent`, `@moq/agent`)—with zero wire changes and zero Pipecat dependency—supporting faster-than-real-time utterance publishing with future timestamps, standardized dynamic track-per-utterance barge-in (`STFU Signal`: retiring the active audio track and cancelling in-flight streams so any generic MoQ player flushes its buffer immediately), `lookahead` buffered playout with instant `reset()`, and deterministic headless WAV I/O plus monotonic turn/event telemetry for [moq-dev/bench](https://github.com/moq-dev/bench)'s self-contained Voice AI harness. Non-goals: integrating STT/LLM/TTS vendors or Pipecat, modifying `demo/voice/`, adding wire or catalog format breaks, or implementing browser AEC (handled in [browser-wasm-aec](/quest/0.24/browser-wasm-aec.md)).

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` on [voice-ai-bench](/quest/0.22.x/voice-ai-bench/README.md)): ✅ standardize on dynamic track-per-utterance barge-in (`STFU Signal`, zero wire changes) and ship a focused `moq-agent` (`rs/moq-agent` + `@moq/agent`) package so both `moq-dev/bench`'s self-contained Voice AI harness (no Pipecat) and real MoQ Voice AI applications share one tested turn/barge-in implementation across Rust and JS.

Implementation steps:

- **Mirrored API design (`rs/moq-agent` + `js/agent` `@moq/agent`):**
  - Mirror public types and lifecycle enums across Rust and TypeScript per `AGENTS.md` (single lifecycle enum, handle-based API without callbacks, `#[non_exhaustive]` Rust configs, `@moq/signals` reactive `in`/`out`/`close()` convention in JS).
  - **Utterance publisher (`Speaker` / `Utterance`):**
    - Opens a fresh named audio track per utterance on a `hang` broadcast (updating the catalog dynamically) and encodes Opus frames with future media timestamps faster than real time (no artificial 1x sleep pacing).
    - `interrupt()` (barge-in / `STFU Signal`) immediately retires/removes the active utterance track from the broadcast and drops/cancels its publisher stream so QUIC stops sending superseded audio bytes, and optionally starts the replacement utterance track seamlessly.
    - Supports configurable subscriber `max_latency` / delivery-budget metadata for dual-speed consumer tests (e.g. fast S2S vs lossless reasoning/archive).
  - **Utterance receiver (`Listener` / `Player`):**
    - Wraps `rs/moq-watch` (native) and `@moq/watch` (browser) with buffered `lookahead` playout (playing faster-than-real-time bursts smoothly from RAM at encoded timestamp pace).
    - Automatically detects utterance track retirement/replacement in the catalog and immediately flushes/resets the playout buffer (`reset()`) without waiting for buffered audio to drain, logging exact monotonic timestamps for first frame received, playout start, underruns, and barge-in silence achieved.
  - **Deterministic headless WAV I/O & telemetry hooks:**
    - Provide clean WAV-in / WAV-out drivers and structured JSONL event logs (connect, first-audio-sent, utterance-start, burst-complete, interrupt-issued, speaker-silent, track-retired) usable directly by `moq-dev/bench`'s MoQ Native and MoQ JS browser adapters without any bespoke benchmark-only protocol hacks.
- **Downstream alignment:**
  - Confirm `moq-dev/hang.live`'s parked `ai-voice-agent.md` can adopt `@moq/agent`'s dynamic track-per-utterance barge-in directly without needing a custom Hang wire signal when resumed.
- **Verification:**
  - Rust unit tests under mocked `kio` clocks + real local loopback tests covering faster-than-real-time burst playout across a simulated blackout, instant barge-in flushing a 6 s buffered utterance within one audio quantum, and zero leftover frames from retired tracks.
  - JS unit tests (Bun) and Chromium browser test verifying `@moq/agent` track-swap barge-in, `lookahead` playout, and clean disposal.
  - Cross-language interop test (`just test interop --all` / Rust↔JS): Rust `moq-agent` publisher → JS `@moq/agent` receiver and JS publisher → Rust receiver.

Public API: new `rs/moq-agent` crate and `@moq/agent` JS package (purely additive). Wire: none.

## Required

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - native `rs/moq-agent` receiver builds on `moq-watch`'s headless PCM pull and playout clock

## Related

- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` Voice AI corpus and barge-in/TTS/WER grading
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` MoQ JS and Native Voice AI adapters consuming `@moq/agent` / `moq-agent`
- [Launch and promote the self-hosted Voice AI demo](/quest/0.22.x/voice-demo-launch.md) - existing Pipecat demo (intentionally left untouched by `m2`)
