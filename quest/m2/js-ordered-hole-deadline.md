# [S] Give an ordered read's owed hole up at its deadline however the clock advances

## Goal

In `@moq/net` (`js/net/src/track.ts`), an ordered read waiting on an owed hole on a non-`07` copy gives the hole up exactly when its budget runs out, whether the clock reaches that instant in one jump or in many small steps.

## Plan

- Reproduce: a `receivedTrack()` read with `latest(Duration.millis(1000))`, `.ordered()`, groups 0 and 2, then `nextGroup()` pending on the hole at 1. Advancing a `manualTime` clock by 1000 ms at once resolves it with group 2; advancing 999 + 1 or 500 + 500 leaves it pending (found on [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958), which leaves it as it found it).
- Likely cause: the staleness wake re-arms from the instant it ran rather than the hole's absolute deadline, so each intermediate wake pushes the deadline out. On a real clock that means any wake before the deadline (another group landing, an update) delays giving the hole up.
- Check whether the Rust `Cursor` ordered path re-arms the same way. Fix at the root and cover the small-step case beside `ordered owed holes follow zero, narrowed, unlimited, and publisher budgets` in `js/net/src/track.test.ts`.

Public API: none. Wire: none.
