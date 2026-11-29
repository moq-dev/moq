# [S] A disposed signal watcher never fires

## Goal

In `@moq/signals`, a listener removed while `Changed.#resolve` is calling listeners is not
called in that pass, so a watcher disposed by an earlier callback never fires again. This
covers `Signal.race(...)`, `subscribe`, `changed(fn)` and `watch`.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Raised by CodeRabbit on [moq-dev/moq#9921](https://github.com/moq-dev/moq/pull/9921)
(`js/signals/src/index.ts:56`); `subscribe` and `changed(fn)` behaved this way before that PR.
`#resolve` copies its listener list and calls every entry. Fix it at the source: skip entries
removed during the pass. Add a test where one callback disposes another watcher of the same
signal and assert the disposed one is not called.
