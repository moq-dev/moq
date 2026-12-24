# [M] Diagnose and fix DVR startup hang on the first frame

## Goal

DVR startup always reaches playback, with the stall reproduced in a deterministic test.

Non-goals: redesigning DVR seek or archive rewind behavior beyond fixing the startup stall; public API or wire changes.

## Plan

### Context

- DVR mode was introduced in [moq-dev/moq#12103](https://github.com/moq-dev/moq/pull/12103). In observed runs, 7 of 43 loads hung on the first frame without advancing into playback, blocking promotion of [try-watch-archive-rewind](/quest/0.22.x/try-watch-archive-rewind.md).
- Triage checked one deadlock hypothesis (startup `delay` outgrowing `historyWindow`'s read window while `Sync.waitForWindow` sleeps until `playing`), and `Consumer.#drained` (`js/hang/src/container/consumer.ts:547`) appears to prevent it on the normal path by marking the track's startup span `complete`. Reproduce and trace the actual hang before editing production code; do not patch speculatively.

### 1. Reproduce and trace the stall

Trace DVR startup (via the existing DVR harnesses such as `test/interop/watch.ts`, `just dev`, or scripted interleavings in `js/watch/src/playback.test.ts`) to capture the exact stuck state when the first frame renders and playback never starts. Inspect the interaction across:

- `Clock.wait` (`js/watch/src/sync.ts:498-512`) and `Sync.#runStartup` (`js/watch/src/sync.ts:705-744`): `phase` stays `"starting"` until `reference !== undefined`, every enabled track has a non-`null` startup `Span`, and each incomplete span covers `delay`.
- `historyWindow` / `subscribeDvr` (`js/watch/src/media.ts:141-236`): initial window sizing against `sync.out.maxDelay`, `open()` narrowing, and `next(media)` parking on `sync.waitForWindow`.
- `Container.Consumer.#run` and `#opening` (`js/hang/src/container/consumer.ts:487-553`): check whether `#full()` backpressure can stall `ordered.nextItem()` before a window drains, whether `#mediaStart` / `#settled()` / `#drained` can fail to fire, and whether `#opening` can park on `refill.priming && (this.#groups.length || !this.#notify)` (`js/hang/src/container/consumer.ts:551`) without a wakeup when `refill.priming` clears.
- Video (`js/watch/src/video/decoder.ts:276-290, 969-984, 1005-1009, 1098-1114, 1317-1347`) and Audio (`js/watch/src/audio/decoder.ts:340-367, 1140-1180, 1245-1255`) startup spans, `#waitForSpace` / ring admission backpressure while `!sync.playing`, `AudioWorklet` / suspended `AudioContext` startup, and cross-track arrival ordering.

### 2. Reproduce in a deterministic failing test

- Capture the exact interleaving that causes the hang in a deterministic mocked-clock unit test (`@moq/clock` `manual()`) in `js/watch/src/playback.test.ts` (and/or `js/watch/src/sync.test.ts`, `js/hang/src/container/consumer.test.ts` matching the root layer).
- Confirm the test fails reliably before the fix without host-clock waits, sleeps, or probabilistic retries.

### 3. Fix the root cause

- Fix the underlying state-machine, wakeup, or window-drain deadlock at its root layer (no watchdog timers, retries, or arbitrary timeouts).
- Verify audio+video, video-only, audio-only, seek, and archive-rewind DVR startup paths all reach playback cleanly.

### 4. Verification

- Confirm the new deterministic regression test fails before the fix and passes after.
- Re-run repeated DVR startup loads on the original repro surface to confirm the first-frame hang no longer reproduces.
- Run `just check` and `just api-diff --deny` (and `test/interop/watch.ts` / `just test interop --all` if `js/hang` or interop behavior changes).

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13605](https://github.com/moq-dev/moq/issues/13605)

## Related

- [Try and promote rewinding a live stream into its archive](/quest/0.22.x/try-watch-archive-rewind.md) - gated on fixing this DVR startup hang before promoting archive rewind
