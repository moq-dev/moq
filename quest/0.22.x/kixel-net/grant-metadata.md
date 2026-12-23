# [M] Let an auth server attach metadata to a connection

## Goal

A `moq_auth::Grant` / `@moq/auth` grant can carry generic metadata about the connection it admits, and `moq-relay` keeps it with the session whatever ALPN was negotiated, so each protocol can deliver it where that fits. Neither the relay nor `kixel-net` interprets it: what it holds, and what identifies a connection, is the auth server's choice. Only the auth server sets it.

This quest covers the grant, admission, and renewal. [Unicast streams](/quest/0.22.x/kixel-net/unicast-stream.md) carry it to the acceptor of each tunnel. Non-goals: standard keys, showing a publisher's metadata to subscribers, metadata in JWT `Claims` or static public flags, and signed metadata.

## Plan

Decided 2026-12-22 (maintainer, reviewed twice by Neon and Opus):
- ✅ Generic metadata on the grant (rejected: `Grant.caller`, one fixed name for tunnels only; metadata under `dial`, which ties it to tunnels when broadcasts want it too). An auth server may attach a device's public certificate details, a user and the agent acting for them, or an ID to look up.
- ✅ Named text entries, `"metadata": { "key": "value" }` (rejected: one opaque value, which logs cannot show and a server relaying another's answer cannot edit; nested JSON, which has no natural type in the bindings).
- ✅ One set, from the auth server's answer for whoever opened the connection, never merged with or added to by relays (rejected: merging each link's own entries in, which can pair two sources' claims into one nobody made). What happens at each hop belongs in logs.
- ✅ At most 4,096 bytes of keys and values and 64 entries, fixed (rejected: 2,048 bytes, which a user, an agent, certificate details, a trace and a few groups can pass, and which saves little since cost follows what is sent; a configurable limit, which makes a tunnel's success depend on its route).
- ✅ Signing, end-to-end encryption, and relays whose word is not taken all come later, on top of the base protocol, which reserves nothing for them (rejected: a permission to pass metadata on, since granting `dial` to a link is already deliberate and a later grant field can narrow it).

Rules:
- The relay never fills metadata from the client, `Request::identity`, or `Request::tls`. The auth server may copy them in.
- Keys are not empty, and neither keys nor values hold control characters. Count decoded UTF-8 bytes, so JSON and the wire agree.
- Each credential keeps its own metadata. A renewed credential is attached beside the one it replaces, and its metadata may name the new token, so differing metadata never refuses it.
- A tunnel carries the metadata of the credential the client presented last among those whose `dial` covers it. Order them by when the client presented them, not by when the auth server answered, which can differ after a reconnect. When that credential ends, new tunnels use the next one.
- A re-check updates metadata in place and affects new tunnels only.
- Too much or malformed metadata makes the grant invalid, like any other bad field. It refuses the session or the attached credential, and on a re-check it ends that credential, media included. Never echo the value. Document that a server trims its metadata before it answers.
- Missing metadata means unidentified. Document that a service never reads it as internal or trusted.
- Relays write metadata to debug logs only, never to metric labels or `.stats` broadcasts, which sessions under a root can read.
- Document that a credential itself (a bearer token, a private key) never goes in: metadata reaches services and logs, and whoever reads a token there can use it. Send the token's ID or the facts it proved.

Steps:
- Add the field to `rs/moq-auth` (`grant.rs`, `wire.rs`, `validate`) and `js/auth` (`contract.ts`, `wire.ts`) in one PR, optional and omitted when empty. Relays reject unknown grant fields, so document that a server checks `Request::relay` before sending it.
- Carry it through `rs/moq-relay` admission, `Refresh`, and re-checks, per credential, sharing one copy. `Lease::granted()` answers with one union of every live credential's `dial`, which cannot say whose metadata applies, so add a lookup by dialed path. Hand it out as its own handle, since `supervise` keeps the `Lease` borrowed.
- Add no cap on how many sets a connection keeps: each credential holds an open AUTH request, so the client's stream limit already bounds them.
- Log it with the session at debug level. Document that a server can copy `Request::id` into it, to match a tunnel's logs on every relay to the connection that opened it.
- Tighten the docs of `link` in `rs/moq-auth/src/grant.rs`, `js/auth/src/contract.ts`, and `doc/bin/relay/{auth,cluster}.md`: it marks another relay, is never set for a client or a device that is not a relay, and unlocks relay limits, hidden routes, the later drain, and, with `dial`, carrying tunnels for others. Say the same of `moq auth serve --mtls-link` (`Policy::mtls_link`), which covers every certificate, so a device's certificate needs a rule with `link = "none"`.
- Extend the shared corpus and both test suites: a renewal with different metadata is accepted, a tunnel takes the last presented covering credential's metadata even when the answers arrive out of order, a client's own claims never reach it, and both limits hold at the boundary.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

What comes later, and why it can wait:
- **Signing**: the client carries a statement from its auth server inside the tunnel, naming the client's key and the service, and signs a fresh challenge from the service. It needs nothing from the relays. Metadata cannot carry it alone, since any service that receives it could replay it.
- **Encryption**: TLS inside the tunnel. Relays still see metadata, path, and protocol, so private facts go inside.
- **Relays whose word is not taken**: a separate grant field, not a new `Link` value, which both languages match exhaustively. A relay that predates the field refuses the grant rather than trusting it, and a server withholds `dial` from such a peer until then.

Public API: one additive field on `moq_auth::Grant` and `@moq/auth`'s grant, a lookup by path on `moq_relay::auth::Lease`, and an error variant. Wire: one optional JSON field on the auth grant.

## Related

- [Report opaque grant-supplied publisher IDs per live broadcast path](/quest/0.23/stats-grant-publisher-id.md) - plans a separate `Grant.publisher` for broadcast stats, which metadata stays out of
- [kixel-net requirements for Kixel actions](https://github.com/moq-dev/moq/issues/12656) - asks for the dialer's provenance on `accept()`
