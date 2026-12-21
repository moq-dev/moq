# [M] Eliminate Firefox publisher 29 ms audio silence on channel-count change

## Goal

Reproduce and eliminate the remaining Firefox-specific ~29 ms silence gap after an audio channel-count change when Firefox publishes to a Chromium player, so Nightly's `Media (Firefox player and publisher)` lane passes `followAudio`'s one-frame (20 ms) silence bound reliably.

Non-goals: loosening the one-frame silence assertion in `test/interop/clients/js/media.ts`, adding retries, or disabling the channel-count change case.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12776](https://github.com/moq-dev/moq/issues/12776) (active red Nightly release-check failure in [run 50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375/job/156220204520)). Placed in `0` per [questline](/quest/README.md) because `Media (Firefox player and publisher)` is a release-check member in [release-checks.md](/quest/0.22.0/ci/release-checks.md) (and [nightly/README.md](/quest/0.22.0/ci/nightly/README.md) carries `## Waiting` and `## Required`, which would block children placed beneath it).

Observed failure: Firefox publishing to Chromium measured 29.025 ms of silence against one 20 ms Opus frame during `audio channel-count change` (`test/interop/clients/js/media.ts:794-795,1704-1710`), even after [moq-dev/moq#12555](https://github.com/moq-dev/moq/pull/12555) (which adjusted `@moq/watch` takeover truncation in `js/watch/src/audio/decoder.ts:1272-1290` and closed [#12273](https://github.com/moq-dev/moq/issues/12273)).

Approach:

1. Reproduce locally with `just test interop --media --timeout 30 --media-publisher firefox --media-engines chromium` (using `--media-cases audio-format` for tight iteration) and inspect the `media-firefox` artifact and `gap-worklet.js` measurements.
2. Trace the channel-count remint end to end across both sides: the Firefox publisher fixture (`test/interop/clients/js/src/fixture.ts:422` `changeAudioChannels`, `js/publish/src/audio/capture.ts`, `js/publish/src/audio/encoder.ts`) and the Chromium player handoff (`js/watch/src/audio/decoder.ts`, `buffer.ts`, `ring-buffer.ts`). Determine whether Firefox's capture/encoder reconfiguration leaves a gap before the reminted stereo track emits its first frame, or whether `@moq/watch`'s takeover drains the outgoing buffer before stereo frames arrive.
3. Fix the root cause so Firefox -> Chromium channel-count switches stay within one 20 ms frame while preserving `followAudio`'s one-frame check, and add a deterministic mocked-clock unit test reproducing the broken handoff (failing before the fix, passing after).
4. Verify `just test interop --media --timeout 30 --media-publisher firefox --media-engines chromium` and `just test media` pass cleanly.

Public API: none. Wire: none.

## Closes

- [#12776](https://github.com/moq-dev/moq/issues/12776)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes the Firefox player/publisher media lane as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage tracking this failure
