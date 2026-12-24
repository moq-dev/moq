# [M] A connection switches sessions without a gap when its credential changes

## Goal

When a connection's credential changes (a `tokens` Signal in `@moq/net`, the
`Tokens` a `moq_tokio::Connection` presents) and the live session cannot
carry it in band, the connection hands over through
[the session handover](https://github.com/moq-dev/moq/pull/12999), establishing the session on
the new credential before it closes the old one, so a room participant's
broadcasts stay announced throughout, as a second client observes, and
viewers' subscriptions carry over as the handover guarantees.

## Plan

Decided 2026-11-26 (maintainer, /quest-plan of moq-dev/hang.live's
follow-ups): plan this upstream rather than work around it in Hang (rejected:
leave it until lite-07 in-band renewal is the default).

Found by [moq-dev/hang.live#53](https://github.com/moq-dev/hang.live/pull/53),
which makes room tokens expire after 2 hours and renews them through the
connection's `tokens` signal. On lite-06 the relay ends the session when the
token it dialed with expires, and the client redials on the renewed one. With
the moq pinned in hang.live (`28d8eb84d6`), a participant vanished from the
other tabs for about 0.6s on each renewal. In-band renewal works only on
`moq-lite-07-wip`, which the client takes only when asked and that pin's relay
refuses.

- Reproduce first as a connection test in each language: a credential replaced on a
  lite-06 session leaves a window with no established session.
- Decided 2026-12-05 (maintainer, `/quest-plan` of
  [the session handover](https://github.com/moq-dev/moq/pull/12999)): ✅ the switch calls the
  same path as the public `handover()`, which that quest builds, so a `tokens`
  caller never decides itself whether the session carries the credential
  (rejected: leaving `tokens` callers to call `handover()` themselves, which
  makes them branch on the version and `urlAuth`). Amended 2026-12-21: there is
  no public `handover()`, so this calls the internal entry points that PR added:
  `Reconnect::handover` in `rs/moq-net/src/reconnect.rs` (drop its
  `expect(dead_code)`) and `Reload.handover` in `js/net/src/connection/reload.ts`. Mind the pitfalls found
  while planning it: do not present the replacement on AUTH where the
  session cannot carry it (or the `Unsupported` verdict in
  `js/net/src/connection/tokens.ts` and `rs/moq-net/src/auth/tokens.rs` ends
  `answered()`), and do not hand over on the internal `tokens` write a
  `Dials` dial makes (`reload.ts`, `auth/tokens.rs`). Replace the credential
  before the old token expires, so the relay never closes the old session
  first.
- Keep in-band renewal as the path whenever the session carries it; this is
  the fallback when it cannot, by version or because the token rides the URL
  (`urlAuth`, which needs a redial even on lite-07). moq-transport renews in
  band too ([moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865)),
  carrying the new credential on its next request and a REQUEST_UPDATE on each
  live subscription and SUBSCRIBE_NAMESPACE, leaving this fallback to
  lite-05/06, `urlAuth`, and a moq-transport session with no live subscribe-side
  request to carry it, such as a publish-only or FETCH-only one.
- Verify from a second client that the broadcast stays announced through the
  handover.

Remotes already stay on screen through your own connection blip (`js/room`),
but not your own broadcast as others see it.
[Rust tokens carry the credential in the URL](/quest/0.24/tokens-url-auth.md) is
the Rust side of replacing a credential on redial.

Public API: none. Wire: none.

## Required

- [Handover holds the old session until the new one announces](/quest/0.24/handover-outbound-announce-sync.md) - without it, a publish-only Rust client's broadcast still goes offline during the handover
