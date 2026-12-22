# [M] Recover a browser page after its first connection fails

## Goal

In `@moq/net` and `@moq/watch`, a browser page whose first connection attempt
fails no longer stays dead with a raw transport error: `@moq/net` stays stopped
without a background retry loop, makes one new attempt each time the page comes
back `online` or into view, and exposes an additive `Connection.retry()` method
that triggers a fresh attempt on both private and shared pooled connections.
`<moq-watch-ui>` shows a plain generic error notice (logging the raw error to
the console only) with a Retry button.

Non-goals: Rust (`rs/moq-net` / `rs/moq-tokio`) keeps failing fast
(browser-only); do not tell failure causes (unauthorized, expired, unreachable)
apart in retry policy or UI copy; do not add a new public UI state signal (the
upcoming `player.out.state` work from
[#12923](https://github.com/moq-dev/moq/issues/12923) will absorb error
display).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on
[#12922](https://github.com/moq-dev/moq/issues/12922)): ✅ after a failed first
connection, make one new attempt each time the page comes back online or into
view, plus a plain generic error message and a Retry button without telling
failure causes apart (rejected: Retry button only without online/visibility
retry; differentiating unauthorized, expired, and unreachable in policy or UI
copy).

Decided 2026-12-22 (maintainer, `/quest-import`): ✅ add a small additive public
redial method on `Connection` (`retry()`) so Retry works reliably for both
private and shared pooled connections (rejected: toggling `enabled`, which fails
when another handle holds a shared pool lease and tears down private origins).

- **Single-attempt recovery in `js/net/src/connection/reload.ts`**:
  - Today `afterDial` (`js/net/src/connection/goaway.ts:150-153`) stops before
    the first established session, `reload.ts:808-815` and `reload.ts:888-894`
    call `#giveUp(...)`, and `reload.ts:636` keeps `state === "gaveUp"` stopped
    across page events. Disabling or changing the URL (`reload.ts:611-620`)
    already resets the sequence.
  - Encode the stop reason in `Sequence` so a failed first connection (dial
    failed or session closed before `#establishedHref === href`) is distinct
    from terminal stops that must never auto-retry on page events (ended `auth`
    handle at `reload.ts:883`, refused GOAWAY redirect at `reload.ts:988`,
    expired `backoff.timeout` at `reload.ts:1230`, `Dials` refusal at
    `reload.ts:691`).
  - Wire `online` (`reload.ts:531-538`), `visibilitychange` / `resume` when
    `!doc.hidden` (`reload.ts:521-528`), and `pageshow` (`reload.ts:514`): when
    stopped on a failed first connection (and enabled with a URL, not suspended
    or hidden, and not already dialing), clear `error`, move the sequence back
    to `"running"`, and make one attempt. If that attempt also fails before
    establishing, return to the failed-first-connection stopped state with no
    background backoff loop. A back-to-back `resume` + `visibilitychange` while
    already dialing must not start a duplicate attempt.
  - Keep truly terminal stops (ended `auth`, refused GOAWAY redirect, expired
    `backoff.timeout`) stopped across `freeze`, `resume`, `visibilitychange`,
    `pagehide`, `pageshow`, and `online`.
- **Additive `Connection.retry(): void` in `js/net/src/connection/pool.ts`**:
  - Mirror `@moq/publish`'s `Camera.retry()` / `Microphone.retry()` contract:
    no-op when closed, disabled, URL-less, `auth`-ended, invalid `versions`,
    already connected, or already dialing, so one handle clicking Retry never
    interrupts a live or in-flight shared session.
  - When stopped on a retryable error (failed first connection, expired retry
    window, or `Dials` refusal) or waiting in backoff, forward to `Reload` via
    `#loop.peek()` to clear `error`, reset backoff state, and start one attempt
    in place. Existing handles sharing a pooled lease (`pool.ts:330-339`,
    `pool.ts:666-668`) recover together over the same `Reload` and `origin`.
  - Confirm `Verdict.dialing()` (`js/net/src/connection/tokens.ts:404-413`)
    clears `#gaveUp` so `answered()` follows the retried dial cleanly.
  - Update `js/net/api/index.api.md`, `pool.ts`/`reload.ts` JSDoc, and
    `doc/lib/index.md:69` to note browser single-attempt retry on
    `online`/visibility and `Connection.retry()`.
- **Plain error notice + Retry button in `js/watch/src/ui/`**:
  - `js/watch/src/ui/indicators.ts:43-48`: show plain `"Could not connect"` for
    `connectionError` without appending `: ${message}`, close codes, or
    transport error lists. Keep raw errors in the console (`reload.ts` warns on
    give-up; warn if any `connection.error` path does not). Leave
    `broadcastError` handling intact.
  - Coordinate a reusable error-notice + Retry button component and CSS in
    `js/watch/src/ui/components/` and `js/watch/src/ui/styles/notice.css` with
    [watch-video-decoder-recovery](/quest/0.22.x/watch-video-decoder-recovery.md):
    whichever quest lands first adds the shared notice/button pattern, and the
    second reuses it with its own click handler.
  - Wire `refusedIndicator` (`js/watch/src/ui/components/refused-indicator.ts`,
    `js/watch/src/ui/element.ts:103`) to render the Retry button when
    `connectionError` is active and invoke `watch.out.connection.peek().retry()`
    so both internal and lent connections work. Hide `centerPlay`
    (`js/watch/src/ui/components/center-play.ts:15-21`) while `connectionError`
    is set so center overlays do not stack.
  - Keep `indicators.ts` internal; add no new public UI state signal.
- **Tests**:
  - Rewrite `js/net/src/connection/reload.test.ts:2567` and update
    `reload.test.ts:412` (both pinned old give-up behavior using an unauthorized
    first dial): verify a failed first dial retries once on `online` and once on
    becoming visible, stays stopped with no backoff loop when the retry fails,
    recovers when it succeeds, and does not double-dial on `resume` +
    `visibilitychange`; keep coverage that ended `auth`, refused GOAWAY
    redirect, and expired `backoff.timeout` stay stopped across all page events.
  - Test `Connection.retry()` in `js/net/src/connection/pool.test.ts` on private
    and shared pooled handles (two handles on one lease recover together;
    `retry()` on a healthy or dialing shared connection is a no-op).
  - Update `js/watch/src/ui/indicators.test.ts:39` and
    `js/watch/src/offline.test.ts:173-177` for the plain generic message, and
    test clicking Retry on both internal and lent connections.

Public API: additive, `Connection.retry(): void` in `@moq/net`. Wire: none.

## Closes

- [#12922](https://github.com/moq-dev/moq/issues/12922)

## Related

- [Recover from video decoder errors with restart, fallback, and Retry](/quest/0.22.x/watch-video-decoder-recovery.md) - shares the Retry button notice pattern in `js/watch/src/ui/`
