# [S] A lite subscriber copy ends with the session's reason when its driver is dropped

## Goal

Dropping or cancelling a `moq-lite` session `Driver` (rather than polling it through
`poll_drain`) ends every copy it still serves with the session's end reason, including a copy
whose last subscriber already left while a reader still holds it, as the IETF subscriber's
`lingering` map does.

## Plan

Found by reading on [moq-dev/moq#10534](https://github.com/moq-dev/moq/pull/10534), not yet
reproduced. `ServeLoop.serving` (`rs/moq-net/src/lite/subscriber.rs`) has no `Drop` and
aborts its copy only inside `poll` once the transport closes. When the last subscriber leaves,
`begin_subscription` removes the copy's `subscribes` entry, so `SubscriptionCleanup` no longer
sees it; `FinishedServe.serving` likewise never ends on drop. An earlier relay teardown test
logged `track::Producer dropped without finish() or abort()` in about 2 of 12 runs, with a
backtrace into moq-net's subscriber side.

First write a test that drops a lite session driver while an unsubscribed but read copy
lingers. If it fires, register lingering copies with `SubscriptionCleanup` or give
`ServeLoop` a `Drop` that ends `serving` with the session's reason. After
[drop-track-abort](/quest/m2/drop-track-abort.md) lands, an unfinished drop is the normal
ephemeral end, so the check is what readers see (the session's reason vs `Dropped`), not the
warning. If the test cannot make it fire, delete this quest.

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ its own m3 quest, since it doesn't block
the 0.22 cut (rejected: folding it into m2's drop-track-abort).

Public API: none. Wire: none.

## Closes

- [#10542](https://github.com/moq-dev/moq/issues/10542)

## Related

- [Delete track and datagram producer abort(err)](/quest/m2/drop-track-abort.md) - changes what an unfinished drop means
