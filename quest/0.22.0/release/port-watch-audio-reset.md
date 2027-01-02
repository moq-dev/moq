# [S] Port Watch.Audio.Decoder.reset() drain fix to 0.22 release

## Goal

Backport the `Watch.Audio.Decoder.reset()` drain fix and regression test from
`main` onto `origin/release` cleanly (without pulling `main`'s breaking `0.23`
rendition-window changes) so `@moq/watch` `0.22.2` can be published via
[cut.md](/quest/0.22.0/release/cut.md) and unblock paired Pipecat `0.22.x`
barge-in validation.

Public API: none (signature unchanged; behavior clarified so `reset()` flushes
all already-received/queued audio for barge-in/interruption rather than only the
render ring, matching `main`'s fix and updated docs). Wire: none.

## Plan

1. **Branch from `origin/release` and cherry-pick/port the fix:**
   - `origin/release` is at `@moq/watch` `0.22.1` (`ef25d7a68d`, with
     `Player.reset()` at `js/watch/src/player.ts:361-364` and `Decoder.reset()`
     at `js/watch/src/audio/decoder.ts:1433-1437`).
   - Port only the `Watch.Audio.Decoder.reset()` drain fix, its doc/docstring
     updates (`js/watch/src/element.ts`, `js/watch/src/sync.ts`,
     `js/watch/src/audio/decoder.ts`, `doc/lib/js/watch.md`), any
     `js/watch/src/audio/buffer.test.ts` update, and its regression test from
     [watch-audio-reset-drain.md](/quest/0/watch-audio-reset-drain.md) onto
     `origin/release`.
   - Do **not** pull `main`'s breaking `0.23` presentation-window / rendition
     changes (`#14726`, `#15011`) into `release`.

2. **Verify on `release`:**
   - Run the `js/watch` test suite (confirming the regression test fails without
     the fix and passes with it, including silence through the cancelled tail,
     prompt second-utterance start, and preserved declared-pause semantics).
   - Run `just api-diff --deny` and `release` checks to confirm zero public API
     or wire changes.

3. **Land and hand off to release cut:**
   - Land the backport PR targeting `release`.
   - Hand off to [cut.md](/quest/0.22.0/release/cut.md) to publish `@moq/watch`
     `0.22.2`, unblocking
     [e2e-validation.md](/quest/0.22.0/release/pipecat/e2e-validation.md)
     ([#15223](https://github.com/moq-dev/moq/pull/15223)) to re-run paired
     Pipecat barge-in validation.

## Required

- [Drain queued audio on Watch.Player.reset()](/quest/0/watch-audio-reset-drain.md)

## Closes

- [#15225](https://github.com/moq-dev/moq/issues/15225)

## Related

- [Validate paired Pipecat 0.22.x end-to-end in headless Chromium](/quest/0.22.0/release/pipecat/e2e-validation.md) -
  re-runs barge-in once `@moq/watch` `0.22.2` publishes
- [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) -
  publishes `@moq/watch` `0.22.2` from `release`
- [PR #15223](https://github.com/moq-dev/moq/pull/15223) - paired Pipecat 0.22
  validation PR blocked by `#15225`
