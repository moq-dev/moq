# [S] Keep routed bounded subscriptions to finished raw tracks resumable after update

## Goal

A routed bounded subscription (`Origin.follow()`) to a finished raw-written timed track in `@moq/net` (`js/net/src/resume.ts`, checking and mirroring Rust `moq-net` parity if affected) resumes delivering groups after `update()` widens its range past a drained window, removing the `growing: true` workaround in `js/watch/src/seek.test.ts` and pinning the repro in tests.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12397](https://github.com/moq-dev/moq/issues/12397) (found while adding timed MSF catalogs to DVR seeking in [moq-dev/moq#12361](https://github.com/moq-dev/moq/pull/12361)).

When a finished timed track written via raw `appendGroup` is consumed through `Origin.follow()`, draining a bounded range (`[2000n, 3000n]`) before the final group (`4000n`) closes the routed subscription (`sub.closed` becomes `null`), so a later `sub.update()` widening the range to `[2000n, 4060n]` hangs instead of yielding the `4000n` group. Direct `route.broadcast.consume()`, unfinished tracks, and `Json.Snapshot.Producer` all resume cleanly, stalling DVR readers that widen `historyWindow` (`js/watch/src/media.ts`) over finished raw tracks.

Guidance:

- Trace why `js/net/src/resume.ts` (and its `Origin.follow()` subscription plumbing) treats a drained bounded window on a finished raw-written track as terminal `sub.closed = null`, and fix it so widening via `update()` resumes delivering groups until the subscription is explicitly closed or actually reaches track end with no wider range requested.
- Check Rust `rs/moq-net` for the identical routed bounded-subscription scenario on a finished raw-written track; mirror the fix and parity test in Rust if affected, or add a regression test confirming Rust already handles it.
- Pin the repro from `#12397` in `js/net` tests and remove the `{ msf: true, growing: true }` workaround in `js/watch/src/seek.test.ts` (keep the separate live-recording `growing: true` case).

Public API: none. Wire: none.

## Closes

- [#12397](https://github.com/moq-dev/moq/issues/12397)
