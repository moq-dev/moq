---
title: moq-auth
description: The authorization contract, the lease a session holds, and the JWT that rides it
---

# moq-auth

[![crates.io](https://img.shields.io/crates/v/moq-auth)](https://crates.io/crates/moq-auth)
[![docs.rs](https://docs.rs/moq-auth/badge.svg)](https://docs.rs/moq-auth)

Everything a party needs to ask for or answer an authorization on
[moq-relay](/bin/relay/auth), as a library. Use it in an auth server that
answers the relay, in a service that mints tokens for clients, or in your own
accept loop that decides in process.

- **Request and grant.** `Request` is the JSON a relay POSTs on each session event (`connect`, `attach`, `revalidate`, `end`), carrying everything it knows about the session and the `relay` software asking. `Grant` is the answer: a publish and a subscribe `Access`, each a [`Prefix`](https://docs.rs/moq-net/latest/moq_net/path/struct.Prefix.html) set (a prefix covers its path and everything beneath it, written `foo/**` as releases before 0.22 read it; any other wildcard is refused) with an optional [bitrate cap](/bin/relay/auth#bitrate-caps), an expiry, a revalidation cadence, optional stats tier and label, and the `Link` that marks a cluster peer or an [upstream link](/bin/relay/cluster#upstream-links). A grant with a field this reader does not know is refused. `Grant::validate` checks the grant contract; the accept loop must enforce its caps or refuse it. Expiry is exact, with no allowance for clock skew.
- **Lease.** `lease::Producer` and `lease::Consumer` are the handle a session holds for its grant: read it, wait for a change, revoke it, and learn why it ended. Whoever runs the accept loop builds the producer, so an embedder can decide in process with no HTTP.
- **Refusals.** `Refusal` carries a `refusal::Reason` (`Refused`, `Forbidden`, `Expired`, or `Malformed`) and optional `root`, `tier`, and `detail` (a `refusal::Detail`, 1 to 32 of `a-z`, `0-9`, `_`, and `-`, that an embedding relay may [map to a session code](/bin/relay/auth); an invalid one reads as absent). A forbidding re-check's detail reaches `lease::Consumer::detail` and the `end` request's `detail`; an in-process decider ends a lease the same way with `lease::Producer::refuse`. An auth server returns it as JSON with HTTP 403; `Client` returns `Error::Refused(refusal)`. A 401 without a JSON reason reads as `Refused`, a 403 without one as `Forbidden`, and unknown reason strings as `Refused`. Set `root` only from a verified credential, never the dialed path. Embedded relay deciders pass the same shape in `auth::Error::Refused`.
- **Client.** `Client` drives a lease against an auth server over `https://`, `unix://`, or loopback `http://`. It revalidates on cadence and retries through an outage until the grant expires, revokes on a 401, 403, or a grant it cannot read or accept, and reports `end` with the session's byte totals.
- **Server** (feature `serve`). `serve::Server` is the reference auth server behind `moq auth serve`: JWTs from the query or the moq-transport SETUP token, certificate grants, anonymous rules, tiers, and session caps. `Server::router` mounts it in your own axum service.
- **Keys and claims.** Generate HMAC, RSA, ECDSA, or EdDSA keys as JWKs, sign `Claims` (`root`, a publish and a subscribe `Access` with their optional `Rate` caps, an expiry, and an optional `TokenId`), and verify them. `Claims::authorize(path)` scopes verified claims to the path a client dialed, exactly as `moq auth serve` does.

```bash
cargo add moq-auth
```

For command-line use, install the [moq CLI](/setup/install) and run
`moq auth generate|sign|verify`, `moq auth serve` for the
[auth server](/bin/relay/auth#auth-server), or `moq auth sessions|revalidate`
to list live sessions and push a re-check through the relay's internal
listener. Examples:
[`basic.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/examples/basic.rs)
and
[`asymmetric.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/examples/asymmetric.rs).
The TypeScript twin, [`@moq/auth`](/lib/js/auth), reads the same request
(except that it reads an `embedded` transport as `unknown`), builds the same
grant, and mints identical tokens.
API: [docs.rs/moq-auth](https://docs.rs/moq-auth).
