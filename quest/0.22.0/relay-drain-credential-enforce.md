# [S] Enforce attached credentials while a moq-relay session drains

## Goal

While `moq-relay` drains a session for shutdown or reconnect, revocations and expiries of attached credentials still narrow or close the session immediately, incoming in-band AUTH requests continue to be verified and attached while draining, and the `shutdown.rs` forced-drain accounting race is fixed, without changing normal credential behavior.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11098](https://github.com/moq-dev/moq/issues/11098) (follow-up to merged [moq-dev/moq#10697](https://github.com/moq-dev/moq/pull/10697)). Placed in `0.22.x` as a Wave 1 patch-safe authorization bug fix in shipped `moq-relay`.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11098](https://github.com/moq-dev/moq/issues/11098)):
- ✅ Keep verifying and attaching incoming in-band AUTH requests while a session is draining, while still enforcing revocations and expiries of attached credentials immediately (rejected: rejecting incoming in-band AUTH immediately during drain).

Verified state on `main`:
- `rs/moq-relay/src/connection.rs:510-536` (`supervise()`) stops polling `lease.outcome()` as soon as it enters `serving.reconnect(&session).await` (line 515) or `serving.drain(&session).await` (line 531), so `Refresh::ended()` (`rs/moq-relay/src/auth/refresh.rs:429-546`) is no longer driven until `drain_timeout` expires. Revoked or expired attached credentials therefore retain their grant during the drain and incoming in-band AUTH requests sit unread in `self.requests`.
- Note: review note #1 in `#11098` (renewed-in-band + revoked-with-`Reconnect`) is already fixed and tested on `main` (`a_last_attachment_reconnect_drains_the_session` at `refresh.rs:1352-1377`) and is out of scope.
- Verified review note #2 (`rs/moq-relay/src/shutdown.rs:427-442, 546-548`): if a reconnect drain hits `sleep_until(deadline)` and exits the loop, then relay shutdown begins while `session.closed().await` is still pending, `started.started()` is no longer polled, so `draining` stays `None` and `Drained::forced` is not incremented.

Implementation guidance:
- Keep polling `lease.outcome()` concurrently with `serving.reconnect(&session)` and `serving.drain(&session)` in `connection.rs:supervise()`.
  - Keep the `Reconnect`-draining credential serving until `drain_timeout` while immediately narrowing/revoking/expiring any other credential (and closing the session immediately if a hard revocation leaves no valid credential or the draining credential itself is hard-revoked).
  - Continue processing incoming in-band AUTH requests through `Refresh` during drain.
- Fix `rs/moq-relay/src/shutdown.rs:427-442` so relay shutdown arriving after a reconnect drain deadline still records `Drained::forced` accurately.
- Add unit/integration tests covering attached-credential revocation and expiry during shutdown and reconnect drains, in-band AUTH during drain, and the `shutdown.rs` forced-drain counter.

Public API: none. Wire: none.

## Closes

- [#11098](https://github.com/moq-dev/moq/issues/11098)
