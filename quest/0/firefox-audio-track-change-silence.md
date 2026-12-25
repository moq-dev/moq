# [M] Eliminate Firefox audio silence gaps during audio track changes

## Goal

Both Firefox player (`just test media --media-engines firefox`) and Firefox publisher (`just test media --media-publisher firefox --media-engines chromium`) complete audio track changes (channel-count changes and rendition switches) without leaving >20 ms of silence (one Opus frame), and the browser media harness reports accurate cross-browser stall diagnostics on Firefox instead of printing false `0` long animation frames.

Boundaries and non-goals: keep the 20 ms Opus silence limit in `test/interop/clients/js/media.ts:804-815` intact (no loosening thresholds, adding retries, or masking flakes) and add no steady-state playback latency; zero public API, wire, Rust, or TLA+ changes.

## Plan

Nightly's `Media (Firefox player and publisher)` job (`.github/workflows/nightly.yml:81-118`, a release-check suite member per [release checks](/quest/0.24/release-checks.md) and [quest/README.md](/quest/README.md)) fails `followAudio` (`test/interop/clients/js/media.ts:744-820`) with >20 ms silence gaps during audio channel-count changes (`:1728-1735`) and audio rendition switches (`:1750-1778`).

Verified triage findings that constrain the investigation:

- **Did not start with [PR #13061](https://github.com/moq-dev/moq/pull/13061)** (merged 2026-12-22): the same audio channel-count step failed earlier on 2026-12-17 ([run 50068637864](https://github.com/moq-dev/moq/actions/runs/50068637864), 21.3 ms) and 2026-12-20 ([run 50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375), 29.0 ms).
- **Not only the Firefox player**: the 2026-12-20 failure ([run 50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375)) ran a Firefox publisher with a Chromium player.
- **False `0` long animation frames on Firefox**: `test/interop/clients/js/src/stalls.ts:22-23` leaves `LONG_FRAMES` empty outside Chromium because Firefox lacks `long-animation-frame`, yet `explainStalls` (`test/interop/clients/js/media.ts:594-595`) still prints `long animation frames: 0`.
- **Root cause is open and traces point away from the handoff itself**: in the 2026-12-25 failure ([run 51799171781](https://github.com/moq-dev/moq/actions/runs/51799171781), 90.7 ms at 143 ms), the 50 ms sampling loop (`SAMPLE_MS = 50` in `test/interop/clients/js/src/contract.ts:81`, `test/interop/clients/js/src/probe.ts:168`) took ~90 ms while video sat on frame 928 and audio ran dry; on 2026-12-23 ([run 51356372413](https://github.com/moq-dev/moq/actions/runs/51356372413), 26.7 ms at 744 ms) and 2026-12-24 ([run 51604982895](https://github.com/moq-dev/moq/actions/runs/51604982895), 34.7 ms at 591 ms) the gap arrived 0.6–0.75 s after the track change ([PR #13329](https://github.com/moq-dev/moq/pull/13329) saw similar late gaps from main-thread starvation, though the host on 2026-12-25 was 59–73% idle after the first sample).

### 1. Fix harness stall diagnostics for Firefox

- Update `test/interop/clients/js/src/stalls.ts` and `explainStalls` in `test/interop/clients/js/media.ts:593-603` so Chromium-only `long-animation-frame` reports `"unavailable"` rather than `0` when the browser does not support that entry type.
- Add a cross-browser main-thread / timer-jitter stall probe (e.g., `requestAnimationFrame` or interval drift logged alongside `LONG_FRAMES`) plus AudioWorklet / decoder timestamp diagnostics (`test/interop/clients/js/public/gap-worklet.js`, `test/interop/clients/js/src/probe.ts`, and `test/interop/clients/js/media.ts`) so Firefox main-thread pauses, decoder stalls, worklet underruns, and publisher stalls are distinguishable on failure.

### 2. Reproduce and isolate the root cause

- Reproduce with `just test media --media-engines firefox` and `just test media --media-publisher firefox --media-engines chromium` (focusing on `audio-format` and `audio-switch` transitions).
- Use the new diagnostics to separate main-thread pause, WebCodecs/audio decoder stall, `AudioWorklet` ring underrun (`js/watch/src/audio/`), and Firefox publisher stall (`@moq/publish`), and verify whether the Firefox player and Firefox publisher failures share one cause or two.

### 3. Fix the proven root cause

- Fix the root cause(s) identified in step 2 without loosening the 20 ms silence limit (`test/interop/clients/js/media.ts:804-815`) and without adding steady-state playback latency.
- If the fix changes `@moq/watch` or `@moq/publish` behavior, add a focused unit or deterministic regression test covering the failure mode.

### 4. Validate across repeated browser interop runs

- Run repeated loops of `just test media --media-engines firefox` and `just test media --media-publisher firefox --media-engines chromium` covering audio channel-count changes and audio rendition switches, confirming zero >20 ms silence gaps and clean stall diagnostics.
- Run `just ci` on the final head.

Public API: none. Wire: none. Rust/TLA+: none.

## Closes

- [#14065](https://github.com/moq-dev/moq/issues/14065)

## Related

- [PR #13061](https://github.com/moq-dev/moq/pull/13061) - closed [#12945](https://github.com/moq-dev/moq/issues/12945) for Chromium; predated by the 2026-12-17 and 2026-12-20 Firefox failures
- [PR #13329](https://github.com/moq-dev/moq/pull/13329) - split handoff vs. steady-state audio gap assertions and observed similar late gaps under main-thread starvation
