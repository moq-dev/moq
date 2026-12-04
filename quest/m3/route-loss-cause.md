# [XS] A subscription ended by its session reports the session's cause

## Goal

When a subscription ends because the session carrying its route died, the
subscriber's warning and `moq`'s exit message name the session's real
cause, such as the idle timeout, rather than `Error: moq: no error`.
Concretely: a clustered `moq export` whose route's relay is `kill -9`'d logs
the idle timeout and exits with it.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9786](https://github.com/moq-dev/moq/issues/9786)):

- ✅ Fix the message only. Moving the export to the surviving relay is
  lite-07's job (rejected: letting fronts re-splice across minted
  identities). On lite-06, each relay session mints its own identity for the
  broadcast (`Identity::minted`). `model/front.rs` deliberately won't splice
  a track onto a route with a different minted identity, since two minted
  routes may carry two different streams. Failover between routes with one
  identity already works (`route_health.rs` `silent_kill`), and lite-07
  carries the publisher's identity, so
  [lite-07 finalization](https://github.com/moq-dev/moq/pull/10595) makes it the default.
  The issue's reply asks the reporter to re-run with `--version
  moq-lite-07-wip` on all four processes.
- m3: a bug in shipped code that a named user hit.

What is known:

- `no error` is how `SessionError::Cancel` displays. `Error::from_transport`
  maps a connection this side closed itself (`CloseKind::Closed`, no code)
  to `Cancel`, and moq-tokio reports QUIC's `LocallyClosed` as `Closed`.
- The subscriber's warning in `lite/subscriber.rs` reads the subscribe
  stream's reset before it checks whether the session closed, so the
  stream's view of the death (`Cancel`) wins over the session's own cause.
- Not confirmed: what closed the connection locally. Reproduce with tracing
  on the export first; the session driver closing it once it ended is the
  likely answer.

Guidance: when a stream read fails because its session ended, report the
session's close cause. Have the CLI's exit error carry it. A test kills a
route's session under a subscriber and asserts on the cause it receives,
not on the message text.

## Closes

- [#9786](https://github.com/moq-dev/moq/issues/9786) - a clustered export that loses its route exits with `no error`

## Related

- [Route health failover](/quest/m3/route-health/failover.md) - measures how long a dead route takes to detect
