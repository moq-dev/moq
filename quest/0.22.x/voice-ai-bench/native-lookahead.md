# [M] Add bounded lookahead buffered playout to moq-mux::sync, moq-audio::playout, and moq-watch

## Goal

Native Rust playback (`rs/moq-mux::sync`, `rs/moq-audio::playout`, and `rs/moq-watch`) supports an additive bounded `lookahead` duration (defaulting to `Duration::ZERO`, mirroring `@moq/watch`'s `Sync` `lookahead` in `js/watch/src/sync.ts`), so faster-than-real-time TTS bursts with future timestamps stay buffered in memory and play smoothly at encoded media pace across network blackouts instead of snapping the playhead forward and skipping audio. Non-goals: wire or catalog changes, adding barge-in truncation semantics (owned by [Hang rendition start/end windows](/quest/0.23/hang-rendition-window.md)), or changing default live-playback behavior when `lookahead` is zero.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` on [voice-ai-bench](/quest/0.22.x/voice-ai-bench/README.md), split out after Round 1 review identified that native `moq_mux::sync` unconditionally re-pins `anchor` on early arrivals unlike `@moq/watch`): ✅ give native Rust playback parity with `@moq/watch`'s `lookahead` mode in `0.22.x` so `moq-dev/bench`'s MoQ Native Voice AI adapters can benchmark faster-than-real-time TTS bursts honestly alongside MoQ JS, while keeping `moq-agent` and `moq-hang-05` barge-in in `0.23`.

Implementation steps:

- **Shared clock (`rs/moq-mux/src/sync.rs`):**
  - Add an additive `lookahead` knob (default `Duration::ZERO`) to `Sync` matching `js/watch/src/sync.ts`'s semantics: when `lookahead > 0`, frames arriving ahead of the current playhead within the `lookahead` bound do not pull `anchor` forward (`arrival.earlier(&anchor)` is suppressed while the arrival stays within `lookahead` of the anchored playhead), whereas arrivals past the bound still re-anchor/snap so unbounded drift is impossible.
  - Keep `lookahead == Duration::ZERO` bit-for-bit identical to current live-streaming behavior.
- **Audio playout (`rs/moq-audio/src/playout.rs`):**
  - Add `pub lookahead: Duration` (default `Duration::ZERO`) to `#[non_exhaustive]` `playout::Config`, widen the ring/stretch trail bound to `stretch.max(lookahead)` (mirroring `js/watch/src/audio/render.ts`'s `Terms.bound`), and apply backpressure upstream when buffered ahead-of-playhead audio reaches `lookahead` so memory remains strictly bounded per track.
- **Synced player (`rs/moq-watch`):**
  - Expose `pub lookahead: Duration` (default `Duration::ZERO`) on `moq_watch::Config` and wire it through `moq_mux::Sync` and `moq_audio::playout::Config` (and optionally a `--lookahead` flag on `moq play` for CLI/bench headless playback).
- **Verification:**
  - Unit tests in `rs/moq-mux` and `rs/moq-audio` on a mocked/paused `kio` clock proving: (a) an 8 s audio burst delivered in 1.5 s with `lookahead = 30s` plays all 8 s at 1x encoded pace with zero skips, zero underruns, and bounded ring depth; (b) an arrival exceeding `lookahead` cleanly re-anchors; (c) `lookahead = 0` preserves existing live behavior unchanged.
  - Headless `moq-watch` test feeding a faster-than-real-time burst followed by a simulated 2 s network outage and verifying continuous gapless PCM output.

Public API: additive `lookahead` config fields in `moq-mux`, `moq-audio`, and `moq-watch` (plus optional `--lookahead` on `moq play`). Wire: none.

## Required

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - wires `lookahead` through `moq_watch::Config` and headless PCM pull

## Related

- [Implement the moq-agent Rust crate](/quest/0.23/agent/rust.md) - consumes bounded lookahead playout for native conversational agents
- [Hang rendition start/end windows for barge-in, splicing, and DVR](/quest/0.23/hang-rendition-window.md) - adds `moq-hang-05` `end` truncation on top of buffered lookahead playout
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` MoQ Native Voice AI TTS-burst adapters
