# [S] Direct DVR playback hands refused tracks to rendition selection

## Goal

In `@moq/watch` direct playback, a DVR read of a track the broadcast
permanently refuses, whether its track info request or its subscription,
drops that rendition from the catalog and reports it, as a live subscription
already does. Selection then falls back to another rendition, or reports the
error when none is left. Cancellation stays silent, and a transient failure
keeps retrying, in both modes.

## Plan

Imported 2026-12-17 from [#12139](https://github.com/moq-dev/moq/issues/12139).
In `js/watch/src/media.ts`, `subscribeMedia` reports a closed subscriber's
error through the `verdicts` callback `watchDirect` registers, unless the
effect was aborted or `NetError.retry(error)` is `Retry.Same`. `subscribeDvr`,
added by [#12103](https://github.com/moq-dev/moq/pull/12103), never consults
`verdicts`. The issue reproduces it with a manual catalog advertising one
video track `local` and a direct broadcast without it: live mode drops
`local` and reports the error, while DVR mode's `track.info()` rejects with
`NotFound` and the catalog keeps `local` with the broadcast still live.

- Move the report into one helper keyed by the `Moq.Broadcast.Consumer`, as
  `verdicts` is, with the existing abort and retry filters. Call it from
  `subscribeMedia` and from `subscribeDvr`, for a rejected `track.info()`
  and for the DVR subscriber's `closed` error.
- Extend the direct broadcast tests to DVR mode: a refused alternate falls
  back to the remaining rendition, a refused last rendition reports the
  error, and a cancelled read or a transient failure reports nothing. See the
  refusal cases fail on `main`.

Public API: none. Wire: none.

## Closes

- [#12139](https://github.com/moq-dev/moq/issues/12139)
