# [S] Restore VideoToolbox Balanced and Quality preset coverage on macOS

## Goal

Restore `Preset::Balanced` and `Preset::Quality` to `presets_reach_the_session_without_buffering_frames` in `rs/moq-video/src/encode/backend/videotoolbox.rs`, run all three presets on a macOS host, and fix whichever side is wrong (the probe expectation or actual VideoToolbox frame queueing) so every preset satisfies `encoder.rs`'s zero-frame-buffering contract.

Non-goals: changing public `moq-video` APIs or relaxing the non-buffering contract for `Preset::Quality` without a maintainer decision.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10763](https://github.com/moq-dev/moq/issues/10763)): ✅ restore all three presets in `presets_reach_the_session_without_buffering_frames` and fix any real VideoToolbox failure found on macOS.

Culprit: [moq-dev/moq#10720](https://github.com/moq-dev/moq/pull/10720) (`84239ecb1c`) narrowed `for preset in [Preset::LowLatency, Preset::Balanced, Preset::Quality]` at `rs/moq-video/src/encode/backend/videotoolbox.rs:910` to `[Preset::LowLatency]` with no explanation in the commit or PR body, leaving the `Preset::Quality` and `Preset::Balanced` match arms right below it dead.

Guidance:

- Restore `[Preset::LowLatency, Preset::Balanced, Preset::Quality]` in `presets_reach_the_session_without_buffering_frames` and run `quest gate cargo nextest run -p moq-video -E 'test(videotoolbox)'` on a macOS host.
- If `Balanced` or `Quality` fails, diagnose whether the host VideoToolbox session actually buffers frames (violating `encoder.rs`'s promise of maximum effort without queueing frames) or whether the test's independent candidate probe disagrees with the production fallback.
- Fix the root cause cleanly. If Apple's VideoToolbox genuinely cannot honor a non-default preset without buffering frames, surface the trade-off under `## Waiting` as a maintainer decision instead of silently skipping or weakening the test.

Public API: none. Wire: none.

## Hosts

- macos - exercises Apple VideoToolbox hardware/framework encoder sessions

## Closes

- [#10763](https://github.com/moq-dev/moq/issues/10763)
