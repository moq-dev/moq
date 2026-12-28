# [S] Harmonize moq-audio and moq-video encode::Capture APIs

## Goal

Align `moq-audio` and `moq-video` `encode::Capture` configuration shape and `on_demand` defaults so both media crates follow one mirrored API across Rust, `moq-cli`, and `moq-ffi`.

Non-goals: removing the working opt-in `pulseaudio` Cargo feature (it enables `cpal`'s PulseAudio host with dedicated 20 ms buffer sizing in `rs/moq-audio/src/playback/device.rs:154-182` for Linux hosts not running PipeWire), changing PipeWire capture exclusion or playback limiter behavior (tracked in `/quest/0.23.x/audio-pipewire-limiter-and-bus-stats.md`), or desktop capture listing (tracked in `/quest/0.23/capture-list.md`).

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan; amended after review verified `pulseaudio` is a live opt-in backend in `rs/moq-audio/src/playback/device.rs:154-182` and `rs/moq-cli/Cargo.toml:84-87` rather than dead code): ✅ harmonize `moq-audio` and `moq-video` `encode::Capture` shape and `on_demand` defaults in `0.23.0` while keeping the opt-in `pulseaudio` backend intact.

Steps:

1. **Harmonize `encode::Capture` (`rs/moq-audio/src/encode/`, `rs/moq-video/src/encode/`)**:
   - Audit `moq_audio::encode::Capture` and `moq_video::encode::Capture` builders, config structs, and `on_demand` defaults so both expose mirrored constructors, field names, and default behavior.
   - Update `rs/moq-cli` and `rs/moq-ffi` callers to match.
2. **Verify**:
   - Mark the PR title with `!`, document migration under `## Impact` for `MIGRATE.md`, and run `just check`, `just rs features`, and `just api-diff`.

Public API: breaking in `moq-audio` and `moq-video` (aligned `encode::Capture` shape and `on_demand` defaults). Wire: none.
