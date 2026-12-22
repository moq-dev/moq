# [M] Eliminate intermittent Chromium audio silence gaps on track changes

## Goal

Root-cause and remove the intermittent 30–150 ms audio silence gap when changing
audio tracks (sample rate, channel count, or rendition switch) in Chromium, so
repeated `just test media --media-cases audio-format,audio-switch` runs and full
`just test media` runs stay within the existing 20 ms one-frame limit with no
retries or looser bounds.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ root-cause and fix the gap
against the existing 20 ms one-frame bound in
`test/interop/clients/js/media.ts:795` (rejected: adding retries, raising the
silence bound, or adding steady-state latency/A/V lag).

- **Reproduce on current `main` first**:
  - Issue `#12945` was observed at `1493ce05db` and `ccd1358efa` across both
    `audio-switch` (rendition switch back) and `audio-format` (channel-count
    change).
  - Since then, [moq-dev/moq#12825](https://github.com/moq-dev/moq/pull/12825)
    landed (`@moq/publish` keeps encoding a replaced audio track until its
    listeners move), which directly targets `audio-format`, though `#12825`'s own
    validation noted failures still recurred on constrained cores and
    `audio-switch` switches between two renditions rather than renaming one.
  - Reproduce on current `main` using `just test media --media-cases audio-format,audio-switch`
    (pinning the test process with `taskset` if needed; never load the shared
    host). Per [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md), if a path
    no longer reproduces on `main`, verify which PR fixed it before deciding what
    remains.
- **Avoid the stale lead in the issue**:
  - The issue's "where to start" points at `#takeover` retiring the outgoing
    track too early, which may be a dead end:
    [moq-dev/moq#12555](https://github.com/moq-dev/moq/pull/12555) (closing
    [moq-dev/moq#12273](https://github.com/moq-dev/moq/issues/12273)) already
    changed `#takeover` (`js/watch/src/audio/decoder.ts:1375-1390`) to keep the
    outgoing decoded tail (`cut = tail ? timestamp.max(tail) : timestamp`),
    `#retire` (`js/watch/src/audio/decoder.ts:1240`) only runs when leaving the
    running phase without a replacement, and `#activate`
    (`js/watch/src/audio/decoder.ts:858`) closes the outgoing attempt only inside
    `#takeover` (`decoder.ts:1381`) once usable PCM (or finish/end) arrives.
- **Trace delivery after the outgoing subscription closes**:
  - In the two longest recorded gaps, the player had already moved to the new
    track while its received audio bytes stood still for 100–150 ms before a
    burst arrived; the source reported no audio holds or long frames, and the
    player's long frames were all under 70 ms with 0 ms blocking (a 32 ms gap
    also occurred at 27–47% host idle).
  - Instrument and trace delivery across the switch boundary after the outgoing
    subscription closes: publisher on-demand/rendition activation, relay
    subscription/group forwarding, WebTransport stream scheduling, and player
    consumer/AudioDecoder/worklet handoff in Chromium.
  - Keep `js/watch/AGENTS.md`'s rule: never add latency or A/V lag to avoid
    underruns.

Verify with a deterministic mocked-clock unit test reproducing the root cause
(failing before the fix, passing after), repeated
`just test media --media-cases audio-format,audio-switch` runs (cases start at
`test/interop/clients/js/media.ts:1696`, one-frame check at `:795`), and a full
`just test media` pass staying within 20 ms.

Public API: none. Wire: none.

## Closes

- [#12945](https://github.com/moq-dev/moq/issues/12945)
