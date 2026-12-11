# [XS] Fix mutes_a_real_microphone for PR #11021's discontinuity flush

## Goal

Update `moq-audio`'s `encode::capture::tests::mutes_a_real_microphone` (`rs/moq-audio/src/encode/capture.rs:1535-1593`) so `just rs audio-devices` drains the flushed pre-mute tail and mute `End` marker per PR `#11021`'s contract, verifies zero audio is published during the muted window, and verifies resumed audio stamps at or after unmute.

Non-goals: reversing PR `#11021`'s flush-on-mute behavior or changing `Producer::discontinuity`.

## Plan

Culprit PR: [moq-dev/moq#11021](https://github.com/moq-dev/moq/pull/11021) (`7008a09bb4`, `feat(audio): a discontinuity flushes the audio it holds instead of dropping it`).

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11168](https://github.com/moq-dev/moq/issues/11168)): ✅ keep PR `#11021`'s flush-on-mute contract and fix `mutes_a_real_microphone` in milestone `0` because `just rs audio-devices` is a release-check suite (rejected: suppressing the lookahead flush on mute; deferring out of `0`).

- Since PR `#11021`, `Producer::discontinuity()` calls `flush_held()` -> `publish_terminal()`, writing an empty keyframe (`Read::End` #1), the flushed pre-mute lookahead tail packet(s), and then `end_published()` -> `track.discontinuity()` (`Read::End` #2, the mute marker).
- PR `#11021` updated the sibling deterministic test `a_player_decodes_a_mute_as_an_end` (`rs/moq-audio/src/encode/capture.rs:1495-1522`) to expect both `End` markers and drain the pre-mute tail, but missed the `#[ignore]` hardware test `mutes_a_real_microphone` (`:1535-1593`), which stops on `Read::End` #1, sleeps 500 ms, unmutes, and immediately reads the unread pre-mute tail frame, panicking with `muted audio was published`.
- Update `mutes_a_real_microphone` to drain through both the terminal tail (verifying its timestamps precede the mute) and the mute `End` marker before verifying silence during the muted window and resumed audio stamping at or after unmute.
- Verify on a host with a real audio input device via `just rs audio-devices` (and keep `a_player_decodes_a_mute_as_an_end` passing in `just check`).

Public API: none. Wire: none.

## Closes

- [#11168](https://github.com/moq-dev/moq/issues/11168)

## Related

- [Release checks](/quest/m3/ci/release-checks.md) - includes `just rs audio-devices`
