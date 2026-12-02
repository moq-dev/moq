# [L] moq-transport carries the session credential on its requests

## Goal

A moq-transport session authorizes with one session credential, as moq-lite
does, and converts to and from per-request tokens only to talk to IETF peers.
Inbound, a verified token on a SUBSCRIBE, FETCH, TRACK_STATUS,
SUBSCRIBE_NAMESPACE, or a REQUEST_UPDATE on one joins the session's scope, and
any later one renews it for every request, the paused ones included. Outbound,
a moq-transport dialer copies its session credential onto each of those
requests, so an IETF origin that reads tokens only from requests admits a
relay or client dialing it. Route credentials (`RouteOptions::with_auth`,
`Route::set_auth`, `Claim::set_auth`) keep their announce scope, so a
PUBLISH_NAMESPACE or PUBLISH token still authorizes its announce alone.

Not goals: new public API, any change to moq-lite, per-subscription
credentials, and scoping grants by request kind.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10144](https://github.com/moq-dev/moq/issues/10144)): ✅ session tokens
only, with moq-transport converting between session and per-request tokens
purely as a compatibility layer, and no new public API (rejected: a public
scope flag on `Request::accept` / `Issued::update`, which only moq-transport
could use; removing route credentials too). This supersedes
[moq-dev/moq#7211](https://github.com/moq-dev/moq/pull/7211)'s rule that a
request token stays with its request and that a token on a REQUEST_UPDATE for
a request admitted without one is refused (`TOKEN_ON_SESSION_REQUEST` in
`rs/moq-net/src/ietf/publisher.rs`). The accepted trade-off: a tokenless
request under a token's prefixes is admitted once that token joined the
scope, and a dialer cannot vary its credential per request.

Decided 2026-12-01 (maintainer, same import): ✅ won't fix the issue's second
need, grants scoped by request kind (`subscribe`, `fetch`, `probe`,
`discover`, `publish` on `auth::Grant`) (rejected: kinds enforced on both
wires). Relays deduplicate requests, so auth per method would need a
Vary-on-auth split: several subscriptions with different tokens on one
connection.

- **Acceptor** (`rs/moq-net/src/auth.rs`, `ietf/publisher.rs`): a request
  token's grant joins `Attached::scope` the way an AUTH token's does, instead
  of the `scoped: None` request path (`the_scope_is_session_tokens_only` pins
  today's rule and changes with it). Delete the `TOKEN_ON_SESSION_REQUEST`
  refusals on SUBSCRIBE and SUBSCRIBE_NAMESPACE updates. `moq-relay`'s
  `Refresh` (`rs/moq-relay/src/auth/refresh.rs`) keeps a request token's grant
  to that request today; it renews the session instead. Rewrite the
  moq-transport paragraph of `doc/bin/relay/auth.md`, which documents the
  per-request rule.
- **Dialer** (`ietf/subscriber.rs`, `ietf/subscriber/tracks.rs`, and
  `js/net/src/ietf/`, whose requests carry only route tokens today): put the
  session's current credential on each SUBSCRIBE, FETCH (fills included),
  TRACK_STATUS, and SUBSCRIBE_NAMESPACE. When it renews, the next request
  carries the new one, and a REQUEST_UPDATE carries it on every live
  SUBSCRIBE and SUBSCRIBE_NAMESPACE still holding the old one before it
  expires, since a previous-release acceptor renews only the request a token
  arrives on. A FETCH can't be updated after `FETCH_OK` (its responder only
  polls for cancellation and token expiry, `ietf/publisher.rs`), so an
  unfinished FETCH whose old credential would expire first is reissued with
  the new one from the first object it has not received.
- **Delete** the request-scoped grant machinery (`RequestGrant`, `Link`'s
  `request_tokens` index, `RequestVerdict`) once nothing uses it. Route
  credentials share it today, so keep only what they need.
- **Tests** across drafts 18 to 23 and lite, from #10144: cluster dials keep
  their own credential; a version that cannot carry one leaves it untouched;
  a fill FETCH carries the current credential and renews the session; one
  renewal on any request renews every request, a paused one needing none of
  its own; a PUBLISH_NAMESPACE token still authorizes only its announce; a rotation
  while a FETCH is stalled reissues it and loses no object.

Run `just test interop --all`, since this changes what moq-transport puts on
the wire. A previous-release acceptor still renews only the request a token
arrives on, so test the new dialer against it too: renewing on one request
must not let its other requests expire there.

## Closes

- [#10144](https://github.com/moq-dev/moq/issues/10144) - A session credential on moq-transport requests, and grants scoped by request kind, on both wires

## Related

- [JS credential switch](/quest/m3/connection-credential-switch.md) - in-band renewal it falls back from
- [Rust tokens in the URL](/quest/m4/tokens-url-auth.md) - the other way a credential reaches the peer
- [Multi-token request cost](/quest/m4/token-auth-followups.md) - profiles the route-token path once this trims it
- [moq-dev/moq#9640](https://github.com/moq-dev/moq/pull/9640) - related open PR
