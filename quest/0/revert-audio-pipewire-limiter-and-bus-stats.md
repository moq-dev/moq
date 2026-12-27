# [S] Revert #14491 (PipeWire rewrite) and #14388 (limiter), and unexport #14487 bus::Stats

## Goal

Before the next `release` cut, revert `#14491` (`86deda121a`, +904 LOC PipeWire playback exclusion rewrite that drops streams on recycled PipeWire global IDs and bypasses sink mute/volume), revert `#14388` (`1821fd476d`, playback lookahead limiter that compresses clean unity audio by 1 dB and shifts `Observer`/`Ledger` by 5 ms), and remove the public `moq_audio::bus::Stats` / `Live::stats()` API added in `#14487` (`4a5af9a54a`, which mixes input-rate and bus-rate frame units) while retaining `#14487`'s live bus dropout smoothing fixes.

Non-goals: reverting `#14487`'s click/dropout smoothing (`cons.smooth()`, `holes` padding, `fade.cut()`), reverting `#14474` (`bus::Driver::skip`, though fix its minor `padding` hysteresis leak at `rs/moq-audio/src/bus.rs:272` while touching `bus.rs`), or reverting `#14477` (Opus adaptive bitrate).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14491` and `#14388`, unexport `#14487`'s `bus::Stats` (keeping dropout smoothing fixes), and punt clean replacements for all three to `0.23` (rejected: full revert of `#14487`; fixing `#14388` in `0.22.0`). None of these commits have shipped on `origin/release`, so unexporting `bus::Stats` is patch-safe with zero semver break.

Steps:

1. **Revert `86deda121a` (`#14491`, PipeWire system capture rewrite)**:
   - Restore `STREAM_CAPTURE_SINK` for `Target::System` in `rs/moq-audio/src/capture/pipewire.rs`, remove the 115-line `Recorder` sandbox heuristics from `rs/moq-audio/src/capture/linux.rs`, and restore concise `Source::System` docs in `rs/moq-audio/src/capture.rs` (preserving `#14490`'s registry metadata edits if any overlap in `Cargo.toml`/`README.md`).
2. **Revert `1821fd476d` (`#14388`, playback lookahead limiter, 0 later touching commits)**:
   - Remove `rs/moq-audio/src/dynamics.rs` (restoring `LimiterStage` cleanly inside `filter/dynamics.rs` as before `#14388`), restore unity-gain playback mixer behavior (`1.0` instead of `0.8912509` in `rs/moq-audio/src/playback/mixer.rs:829`), and restore unshifted `Ledger::add` / `Observer` alignment.
3. **Unexport `bus::Stats` from `#14487` (`rs/moq-audio/src/bus.rs:1359-1430`)**:
   - Remove `pub struct Stats`, `Live::stats()`, `LiveCounts`, and stats fields/doc comments from `rs/moq-audio/src/bus.rs` and `rs/moq-audio/src/lib.rs` (or keep strictly private tests if needed), while keeping all dropout smoothing, hole tagging, and fade fixes from `#14487` intact (and preserving `#14477`'s Opus changes).
   - While in `rs/moq-audio/src/bus.rs:272` / `ring.rs:989-1011`, clear/recompute `ring.padding` hysteresis when `Stretching::skip` (`#14474`) consumes past the padded lead so post-skip reads do not latch silence, and discard frames before the 3 ms tail in `ring::Consumer::skip_live` (`ring.rs:1331-1361`) instead of rendering up to 200 ms under `mixer.lock()`.

Validation:

- Run `just rs fast moq-audio`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.
- Confirm `moq_audio::bus::Stats` and `moq_audio::bus::Live::stats` are absent from the public Rust API.

Public API: removes unreleased `main`-only `moq_audio::bus::Stats` and `Live::stats()` before publication (patch-safe against `origin/release`). Wire: none.

## Related

- [Redesign PipeWire playback exclusion, 0 dBFS playback limiter, and unified audio bus stats in 0.23](/quest/0.23/audio-pipewire-limiter-and-bus-stats.md) - `0.23` successor for `#14491`, `#14388`, and `#14487` stats
