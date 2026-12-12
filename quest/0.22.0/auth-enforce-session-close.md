# [S] Stop auth::Enforce from reporting Unauthorized on peer session close

## Goal

When a peer closes a `moq-lite-07` session or transport, `auth::Enforce` does not mistake the terminated AUTH stream for a revoked or empty grant, does not log `publishing outside our grant; closing the session`, and preserves the real close reason (`SessionError::Timeout`, transport close, etc.) instead of replacing it with `StreamError::Unauthorized`, while live grant revocations/expiries keep the session open (withdrawing affected routes so a fresh token can restore them) and new out-of-grant publish attempts still close with `Unauthorized`.

## Plan

Verified root cause:

1. `Driver::poll_protocol` (`rs/moq-net/src/lite/session.rs`) polls `self.auth.poll(waiter)` before `self.publisher.poll(waiter)`.
2. When the remote peer closes the transport after `AUTH_OK`, `PresentToken::poll` drives `Link::ended` / `Attached::end` (`rs/moq-net/src/auth.rs`), which transitions the setup slot to `Phase::Ended` and calls `Attached::recompute()` without distinguishing transport/session teardown from peer refusal or revocation.
3. `Attached::recompute()` sees `self.replied == true` with no remaining `Phase::Granted` slots and replaces `self.union` with `Some(Grant::default())`.
4. On the same poll, `Publisher::poll` (`rs/moq-net/src/lite/publisher.rs`) polls `self.enforce` before `Stream::poll_accept(&self.accept, ...)`. Any broadcast racing announce/pending sees the empty `Grant::default()`, logs `ERROR publishing outside our grant; closing the session`, and closes the session with `StreamError::Unauthorized`.

Fix:

- Separate transport/session teardown (`session.poll_ending(waiter)` / non-verdict transport closure) from explicit grant changes so a dying session does not strip `union` into an empty grant that trips `Enforce::poll`, and ensure `Publisher::poll` / `Enforce::poll` do not emit `Unauthorized` once the session is ending.
- Preserve existing live-session grant revocation/expiry semantics: when a token is refused, revoked, or expires on a live session, scope the change to the affected grant (withdrawing affected routes while keeping the session alive so a fresh token can restore them) and preserve `Watch` / `Permit` retry semantics on shared handles. Reserve session-level `Unauthorized` for genuinely out-of-grant announcements/publishes.
- Check `js/net` (`js/net/src/auth.ts` / `lite/publisher.ts`) for an equivalent transport-close race and fix in the same PR if present.
- Add a regression test reproducing transport/session close after `AUTH_OK` with a concurrent broadcast announcement, asserting the real close reason is preserved and `Unauthorized` is not reported, plus a negative test verifying that a new out-of-grant announcement on a live session still closes with `Unauthorized` (while live token expiry/revocation withdraws routes without killing the session).

Public API: none. Wire: none.

## Closes

- [#11408](https://github.com/moq-dev/moq/issues/11408)
