# [S] Stop AAC encoder lookahead tail from crossing mute or gap markers in @moq/publish

## Goal

`@moq/publish` AAC silence/mute, disable, and capture-gap boundaries never leak pre-gap lookahead audio past the gap marker or into the muted interval on resume.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11033](https://github.com/moq-dev/moq/issues/11033)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) (rejected: closing as low-severity AAC-only tail).

Implementation guidance:
- Currently `js/publish/src/audio/encoder.ts:782-796,862-891,998-1014` keeps one `AudioEncoder` instance across mute, disable, voice-gate pause, and capture gaps without flushing. After [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) adds AAC priming timestamp shift, the ~44 ms pre-mute lookahead tail lands inside the muted interval right before resume.
- Pick and verify the cleanest cross-browser WebCodecs boundary mechanism on top of `#10991`'s priming pipeline (for example, resetting/recreating the AAC `AudioEncoder` on resume with priming discard vs flushing and draining/clamping pre-gap frames before emitting `discontinuity()`), ensuring Chromium, Safari, and Firefox WebCodecs quirks are handled cleanly without re-introducing timestamp drift.
- Add unit and browser/WebCodecs regression tests verifying that muting/unmuting and capture gaps with AAC emit zero pre-gap samples after the discontinuity marker or inside the muted span.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10991](https://github.com/moq-dev/moq/pull/10991) lands WebCodecs AAC priming shift in `js/publish/src/audio/encoder.ts`. Check it merged into `main`, then delete this item.

## Closes

- [#11033](https://github.com/moq-dev/moq/issues/11033)
