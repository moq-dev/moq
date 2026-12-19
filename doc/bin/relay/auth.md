---
title: Authentication
description: "One auth contract for moq-relay: an auth server per session, or a static anonymous grant"
---

# Authentication

A relay admits a session in exactly one of two ways:

| Flag | What admits |
| --- | --- |
| `--auth-url` | An auth server, asked once per session event with everything the relay knows. `moq auth serve` is the reference server; a Worker or a service of your own answers the same contract. |
| `--auth-public` | A static grant for anonymous sessions: prefixes rooted at `/`, like a token with an empty root. No server. |

Setting both, or neither, fails at startup; an application that embeds the
relay may leave both unset and decide [in process](#in-process) instead.
Nothing else admits anyone: a verified client certificate is a fact the server
weighs, never a grant on its own. A grant names publish and subscribe rights as
path prefixes under a root, and the session can only see that part of the tree.

## The contract

The relay POSTs one JSON body per session event (`connect`, `attach`, `revalidate`,
`end`) to `--auth-url` and reads a grant back. The request carries everything
the relay knows: a session id, its own `node` name, the `relay` software
(`moq-relay/0.22.0`), the transport, addresses,
SNI and ALPN, the path and query exactly as dialed, the SETUP
`token` (or, on `attach`, the credential attached in band), the declared role and implementation, the verified client
certificate, and the verified peer [`identity`](#embedded-transports) an embedder's transport reports. Nothing is parsed on the server's behalf: the `jwt` query parameter is a convention of
`moq auth serve`, not of the relay. A path with a `.` or `..` segment is refused
before the server is asked: a URL transport resolves those away, but a SETUP
path arrives verbatim. The grant answers with `publish` and
`subscribe` prefix lists, each optionally [capped](#bitrate-caps), and optionally a `root` alias, read-only `mounts`,
`expires`, a `revalidate` cadence, a stats `tier` and `label`, and a `link` (`peer` or
`upstream`) to mark another relay and an [upstream link](/bin/relay/cluster#upstream-links).
The `publish` object may also name `exclude_hidden`, prefixes beneath which the session publishes
no hidden (`.`-led) path, even through a covering `path`, as in
`{"path": ["**"], "exclude_hidden": ["robot/d/**"]}`. The exclusion holds on the relay the session
reaches, so whoever does serve such a path publishes it exactly, a route more specific than any
prefix covering it. A relay before 0.22 refuses it, so send it only to one whose request names a `relay`.
A `tier` is `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`, such as `region/sjc`,
because it becomes a metrics label: a grant naming any other tier is an auth server error, and a refusal naming one reads as unattributed.
The fields are documented on `moq_auth::Request` and `moq_auth::Grant`
([Rust](/lib/rs/moq-auth), [TypeScript](/lib/js/auth)).

The relay reads a grant as strictly as a token's [claims](#claims): a field it
does not know refuses the session, since a field added later may narrow the
grant. A relay before 0.22 sends no `relay` and ignores a field it does not
know, enforcing the grant without it, so a server branches on `relay` before
sending a field newer than 0.22. Such a relay reads a bare `foo` as one path, so
`moq_auth` and `@moq/auth`'s `GrantSchema` spell each prefix as `foo/**` or `**`,
which every relay reads as the subtree. It also reads `peer: true` in place of
`link` and knows no upstream: `moq_auth` writes `peer: true` beside every `link`, so that
relay admits an upstream as a plain peer, which can carry traffic between two upstreams.
Where that matters, refuse the session when the request has no `relay` (or one older than 0.22),
and check that any auth proxy forwards `relay` to the backend that decides. Alone, `peer: true` reads as `link: "peer"`, and a
grant naming a `link` beside `peer: false` is refused.

`server_name` is the SNI that selected the relay's certificate. It is absent
over plaintext and for an IP-literal dial, and
never filled from a `Host` header or a WebTransport authority. The client still picks it among the names
the relay serves, so a hostname-scoped server binds the tenant to the
credential, not to `server_name` alone.

`host` is the host the client dialed, without its port: the `Host` header or
URL authority on HTTP, WebSocket, and WebTransport, and the SNI on raw QUIC and
`tls://`. Unlike `server_name` it is present over plaintext, so a server that
scopes tenants by hostname can read `host`; it is just as client-chosen.

**Connect.** A 2xx with a grant admits. A 403 can carry JSON such as
`{"reason":"expired","root":"rooms/123","tier":"edge"}`. The reason is
`refused`, `forbidden`, `expired`, or `malformed` (the token does not parse);
unknown reason strings read as `refused`.
A 401 without a JSON reason reads as `refused` (no valid credential), and a 403
without one as `forbidden` (a valid credential that does not reach this path).
An auth server that answers a plain 403 for a credential it cannot verify is
counted as `forbidden`: answer 401 or a JSON `reason` instead. Optional `root` and
`tier` attribute refusal counters, with an absent tier using the default.
Only name a root from a verified credential, including an expired token whose
signature and key scope were verified. Never copy the unverified dialed path
into `root`: that would let callers create unbounded stats entries.
Anything else,
including a timeout, refuses and logs an error, so
nothing is admitted because the server was down. A grant that names nothing
refuses as `forbidden`, and one already expired refuses as `expired`: expiry is exact, with no grace for
clock skew, so keep the auth server's clock in sync. A 2xx the relay cannot
read or accept (an unknown field, a `revalidate` without `expires`, an invalid
`tier` or `label`) is logged as the server's fault and refuses the session for
good, as `Unauthorized`, since asking again gets the same answer. WebSocket admission
happens after SETUP, just like QUIC, so auth never fails the upgrade: rejected
credentials (401 or 403) close the session as `Unauthorized`, or as `Expired`
or `MalformedAuthToken` for those reasons, and an unreachable auth server closes
it with application code 502. A close before the client's first session on a URL
was admitted stops its reconnect loop, whatever the code: new `tokens` alone do
not restart it, a new URL or a disable and re-enable does.

**Refusal detail.** A `forbidden` refusal may add a `detail`, 1 to 32 of `a-z`,
`0-9`, `_`, and `-`, such as `{"reason":"forbidden","detail":"plan-limit"}`, naming
why in the application's own terms. An application that [embeds](/bin/relay/#embed)
the relay sets `auth.codes` (`moq_relay::auth::Codes`, or `Auth::with_codes` on an `Auth` it
builds, whose own accept loop rejects with `Auth::session_error`) to map a detail it recognizes to
an application session code, which a forbidden session then closes with, at admission,
on a revalidation, and for an in-band token, instead of `Unauthorized`. Map outside
400 to 599, which the relay already uses for HTTP statuses such as 502. A detail it does not
recognize, or any detail without that mapping, still closes the session as `Unauthorized`.
An invalid detail reads as absent and keeps the reason. HTTP refusals and the
`sessions_refused` counters never depend on the detail.

**Revalidate.** On the grant's cadence the relay asks again. A grant with the
same `root`, `mounts`, and publish `exclude_hidden` resizes the live session in place, narrower or wider,
so a moderation decision lands on the session it targets and can be lifted the
same way: what falls outside a narrower grant resets with `Unauthorized`, the
broadcasts the session published outside it abort, and everything else keeps
flowing. A wider grant brings those paths back within the admitted root and
SETUP role. A one-shot HTTP `/fetch` ends on a narrower grant instead. A
changed `root`, `mounts`, publish `exclude_hidden`, or `link`, a grant the relay cannot read or accept, or a 401 or 403, ends that
credential's grant, which closes the session unless an
[in-band](#in-band-renewal) credential still holds it. A changed `tier` or
`label` keeps the session and moves its later stats. Any other failure retries with backoff and the session lives
until `expires`, so an outage always has the bound the server chose. A grant
with `revalidate` must set `expires` for that reason. A session that
reaches `expires` closes as `Expired` rather than `Unauthorized`. Once a URL has
admitted a session, the client keeps redialing it with backoff after any close,
`Expired` included, presenting whatever credentials it holds then: a
`Moq.Connection` given renewing `tokens` recovers on the next dial, while one
whose only credential is an expired `?jwt=` in its URL keeps being refused with
`Expired` until it is given a new URL.

**End.** Every close reports `end` with the reason, the duration, and the
bytes sent and received, plus the refusal's `detail` when a revalidation ended it as `forbidden`. An event with `auth` names one attached credential;
its `end` releases only that credential. Without `auth`, `end` closes the
connection, after every attachment has reported its own end. A shutdown waits
for these reports before exiting. Auth servers must accept `attach` and handle `auth` before enabling
in-band credentials. An older server refuses `attach` before a credential is admitted.

**The link.** `https://` presents the relay's `connect.tls` client certificate
when one is configured, so a remote server can tell which relay is asking;
`unix://` speaks HTTP over a socket; `http://` is accepted for a loopback host
only. HTTPS verifies the URL's hostname with system roots. For a private CA,
set `auth.root` to PEM paths (or repeat `--auth-root`); these replace system
trust for auth only and reload for new connections when rotated. Mesh roots,
fingerprints, insecure mode, and hostname overrides never apply to auth.
A server that requires a shared secret, as `moq auth serve --listen-secret`
does, reads it from the URL's userinfo (see [Auth server](#auth-server)).
Redirects are not followed, since each request
carries a credential: point `url` at the final address.

```toml
[auth]
url = "http://127.0.0.1:4440/"
```

### Push

An operator or the auth server can ask a node to re-check sessions now instead
of waiting for the cadence, so a kick, a gate, or a retier lands in one round
trip. A push decides nothing: the relay asks the server again and applies its
answer exactly as a scheduled re-check would. The internal listener selects
sessions by the fields the server already saw; see
[`/sessions`](/bin/relay/http#get-sessions).

```bash
# Kick one session.
curl -X POST 'http://127.0.0.1:9101/sessions/revalidate?id=00ff'

# Re-check everyone under a path.
curl -X POST 'http://127.0.0.1:9101/sessions/revalidate?prefix=demo'

moq auth revalidate --internal-url http://127.0.0.1:9101 --id 00ff
```

A push reaches one node. The server already knows each session's `node` from
`connect` and calls that relay.

## Tokens

With `moq auth serve`, a client presents a JWT in `?jwt=`. Generate a key,
sign a token, hand it to the client. Install the [moq CLI](/setup/install)
and use its `moq auth` subcommand.

```bash
# Asymmetric: the relay only needs public.jwk. ES384 rather than ES256 or EdDSA, which rely on 256-bit curves.
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk

# Let the bearer publish under rooms/123/alice and subscribe to anything in rooms/123.
# The token expires in an hour unless --ttl, --expires, or --unbounded says otherwise.
moq auth sign --key private.jwk --root rooms/123 --publish alice --subscribe '' > alice.jwt

moq auth verify --key public.jwk --in alice.jwt
```

```bash
moq auth serve --key public.jwk   # or --key-dir /etc/moq/keys/ or --key-set /etc/moq/keys.jwks
```

A native client passes it as `--connect-token <token>` (or `MOQ_CONNECT_TOKEN`)
and dials `https://relay.example.com/rooms/123`. The first token is the
connection credential, sent in SETUP: moq-lite-07's Token parameter, or
moq-transport's `AUTHORIZATION TOKEN` option with Token Type 0. While the client
also offers a version that cannot carry it (moq-lite before 07), it sends the
same value as `?jwt=`, which `moq auth serve` admits since they match; two
different values are refused. A URL token can land in server and proxy access
logs, so to keep it out, offer only versions that carry it in SETUP, such as
`--connect-version moq-lite-07`; a relay that predates SETUP tokens then
cannot receive it. Each further token is presented
[in band](#in-band-renewal) and widens the session's grant. A URL that already
carries a `?jwt=`, such as a cluster peer's, keeps it as the connection
credential, and every configured token then rides in band. Dialing
`?jwt=<token>` directly still works, and reaches relays that predate SETUP
tokens; a query carrying two `jwt` parameters is refused. HMAC, RSA, ECDSA, and EdDSA keys all work. A private RSA key must be a complete two-prime JWK (see [moq-auth](/lib/rs/moq-auth) for its fields); export one from your provider, or generate one with `moq auth generate --algorithm RS256`. A
key can itself be **scoped** at generation (`--root`, `--publish`,
`--subscribe`), after which it can never sign a broader token.

### In-band renewal

On moq-lite-07 a client can present another JWT without reconnecting.
Present its replacement before the current grant expires and keep the returned
token handle alive.
The auth handle a reconnecting connection owns (native `Connection::auth()`,
JavaScript `connection.auth`) presents its tokens again on every reconnect.
A native client can instead replace its configured tokens through its
connection's tokens (`Connection::tokens()`, `session.tokens()` in the
bindings): the next dial presents them, a live session presents them in band and
withdraws each old one once its replacement is answered, `answered()` reports
the relay's verdict, `watch(&token)` (JavaScript `connection.watch(token)`, not
yet in the bindings) follows one token's own verdict and grant past it, such as a
later revocation, and once a session has connected, a refusal that closes
it is retried with backoff like any other failure, within the retry window,
presenting whatever tokens are current.
Older versions refuse in-band tokens.

Each accepted token adds its publish and subscribe prefixes to the session's
union, within its admitted root and SETUP role. A publish-only connection cannot
become a subscriber. A replacement must retain the root, mounts, and routing
classification. Dropping a token handle, expiry, or refusal at revalidation
removes that token's grant: streams that lose permission reset, and other grants
keep the connection alive. A refused new token leaves existing grants alone.
The grant reports its real expiry so the client can renew in time.

The relay verifies a presented JWT through the same admission path, preserving
the connection's identity. The auth server sees `attach` for the same session
id, with a fresh `auth` id that also names its revalidations and end. The
attached credential arrives in `token` (`kind` 0, any bytes) and `query` stays
exactly as dialed, still holding the connection's first credential, so read an
event with `auth` from `token` alone; `moq auth serve` does, and for now also reads the
attached credential from the query's `jwt` when a previous-release relay sends no `token`. Attached grants revalidate and end
independently. Each JWT counts against its own `--limits-token` cap while any
credential using it remains on that connection. The initial credential remains
responsible for the connection's stats tier.
Certificate sessions cannot renew a certificate in band, and public rules
cannot verify a presented token; both refuse it as unsupported. A session an
[embedded transport](#embedded-transports) verified accepts in-band tokens only
under a decider that verifies tokens; identity alone does not change the refusal for
public rules. Each `attach` carries the connection's `identity` beside the attached `token`. On moq-transport,
a request's `AUTHORIZATION TOKEN` is a session credential. Each distinct token on a
`SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, or `SUBSCRIBE_NAMESPACE`, or on a
`REQUEST_UPDATE` for one, is verified once per session, and its grant joins the
session's grant like an in-band token's, outliving the request that carried it:
a later request under it is admitted with or without a token, and a newer token
renews every request at once, paused ones included. A token only adds to what
the session allows: a request the session already covers is served at once while
its token verifies, and a refused token, or one a relay that verifies no tokens
turns away, refuses only a request nothing else covers. The session keeps the
newest such token's grant: once a newer one is granted, the one before leaves the
session and its lease at the auth server ends. The grant leaves the session when it
expires, is refused at revalidation, or the session ends, and requests nothing else
covers then end as unauthorized. A route's token on a `PUBLISH_NAMESPACE` or `PUBLISH` still admits
only the requests naming it, independently of the session's grant: a
`PUBLISH_NAMESPACE` grant must cover the whole namespace (a grant of `room/a`
does not admit announcing `room`), the last naming request ending releases the
lease at the auth server, and a later request verifies the token again. Its
expiry ends every request naming it and says so, so the client knows to renew
it: a request not yet answered is refused with `EXPIRED_AUTH_TOKEN`, and a
`PUBLISH_NAMESPACE` already answered cancels its request stream both ways with
it. A revoked route token ends them without it. A native client dialing over
moq-transport carries its connection credential on each `SUBSCRIBE`, `FETCH`,
`TRACK_STATUS`, and `SUBSCRIBE_NAMESPACE`, so a relay or origin that reads tokens
only from requests admits it. After a token change (`Connection::tokens()`) the
next request carries the new one, and a `REQUEST_UPDATE` carries it on every
live subscription and `SUBSCRIBE_NAMESPACE`, since a previous-release relay
renews only the request a token arrives on; a `FETCH` keeps the token it went out
with. A dial whose URL brings its own `?jwt=`, as a cluster peer's does, keeps
carrying that one, and one whose tokens a per-dial signer (`Dials`) made carries
none, since its proof is presented once, in `SETUP`. A session verifies at most
128 tokens at once, counting
checks still running past the admission timeout. Later tokens wait their turn
rather than being refused. Each HTTP request is admitted on its own, so an
HTTP/2 connection carries at most as many requests at once, and the client
queues the rest. A waiting token the peer withdraws never reaches the
auth server. The ten-second admission timeout counts from a token's arrival, so
one that times out while waiting is refused without being sent. A sent check
always runs to completion, so the connection's `end` stays its last request and
`--limits-token` counts stay exact. On moq-lite, an
auth server that cannot answer, by timeout or outage, refuses a token as a
transient error, and the client presents it again after a backoff of 1s
doubling to 30s. On moq-transport the refusal is final and the token ends. Retrying
never extends an accepted grant, so a session whose last grant expires during an
outage still closes.

### Claims

| Claim | Meaning |
| --- | --- |
| `root` | Base path. Optional. |
| `publish` | Prefixes the bearer may publish under `root`, each covering itself and everything beneath it. `""` means everything; omitted means no publishing. |
| `subscribe` | Prefixes the bearer may subscribe to under `root`. Same rules. |
| `exp`, `iat`, `nbf` | Expiry, issue time, and not-before. `exp` ends that credential's grant, including after connect; another accepted token can keep the session alive. A token is refused from its `exp` on and before its `nbf`. |
| `jti` | The token's ID, which its issuer may record to revoke it: 1 to 128 printable ASCII characters, without spaces. Optional; `moq auth sign --id` writes one. |
| `iss`, `sub` | Read and ignored. |

Any other claim refuses the token with its name, `aud` included: an unknown
claim may narrow the grant, and a misspelled `root` would otherwise widen it to
everything. Put application data somewhere other than the token.

Tokens and key scopes from the older `moq-token` format still verify: each
`put` and `get` entry reads as the same prefix. Nothing writes that
form any more, so a verifier that reads only `put` and `get`, such as moq-relay
0.14 and earlier, refuses a new token.

### Bitrate caps

A role may cap its bitrate, in bits per second, by naming its prefixes as
`{"path":["alice"],"rate":8000000}` in a token or an auth-server grant. A
`publish` cap bounds what the session sends the relay, and a `subscribe` cap
what the relay sends it. Each direction can burst by one second of its rate.
Older relays refuse a capped role.

QUIC and WebTransport count QUIC overhead and retransmissions. WebSocket counts bytes on
the upgraded stream, including framing but excluding TLS and TCP overhead.
Pacing starts at admission. Bytes already buffered during SETUP do not
count toward the burst. TCP can queue more bytes before the publisher
feels backpressure. On Linux, setting the send buffer disables autotuning.
Lifting the cap requests the system maximum, so the kernel buffer limit
can still constrain throughput on long paths.
`tls://`, plaintext qmux over TCP, Unix sockets and HTTP `/fetch` and
`/announced` refuse capped grants.

When in-band tokens
add grants to one session, each direction takes the highest cap among them, and
a grant giving that direction paths without a cap lifts it. A cap changed at
revalidation applies to the live session.

Every QUIC session starts with only the flow-control credit its SETUP needs, so
a client cannot bank the full `[quic] receive_window` before its cap applies;
the relay opens the window once it admits the session.

### Path matching

Grants are [prefixes](https://docs.rs/moq-net/latest/moq_net/path/struct.Prefix.html) relative to `root`: `foo`
covers `foo` and everything beneath it, and the empty prefix `""` covers
everything. A grant takes no wildcard: `foo/**`, `**`, `live/*`, or `cam-*.hang`
is refused in `moq auth serve` rules, relay config, and CLI flags, with a
message naming the prefix to write instead. Tokens, key scopes, and auth
server grants spell each prefix as the subtree pattern releases before 0.22
read, `foo/**` and `**`, and read that spelling back as the prefix, so they work
with relays and verifiers on either side of the upgrade; any other wildcard
there is refused.
Matching is on path boundaries (`foo` covers `foo/bar` but not `foobar`), and the relay
announces, publishes, and resolves only paths inside the grant. `moq auth
serve` authorizes the token at the dialed path: the path may equal the root,
extend it (which narrows the grant), or be a parent of it (the grant still
applies at the root). An unrelated path is rejected.

The session's root is always the path it dialed, and what it sees is named
relative to that. For a grant of `demo` from the root:

| Dialed | Session root | Granted |
| --- | --- | --- |
| `/demo/bar` | `demo/bar` | everything (`""`) |
| `/demo` | `demo` | everything (`""`) |
| `/` | \`\` | `demo` |
| `/other` | refused | |

Anonymous and mTLS rules, on the relay and in `moq auth serve`, are authorized
the same way, as a token with an empty root.

| root | publish | subscribe | Publish | Subscribe |
| --- | --- | --- | --- | --- |
| `demo` | `my-stream` | `""` | `demo/my-stream` | `demo` |
| `demo` | (none) | `""` | nothing | `demo` |
| `""` | `""` | `""` | everything | everything |

Libraries: [`moq-auth`](/lib/rs/moq-auth) (Rust) and [`@moq/auth`](/lib/js/auth) (TypeScript) sign and verify the same tokens.

## Anonymous access

```toml
[auth]
public = "anon"                       # anyone may publish and subscribe under anon/

# or asymmetric rules:
public_subscribe = ["anon", "demo"]
public_publish = ["anon"]
```

A static grant with no expiry and no re-check. Nothing here verifies a token,
so a session presenting one is refused rather than admitted on the public
grant. The prefixes are rooted at `/`, like a token with an empty root (see
[Path matching](#path-matching)): `anon` admits a session dialed at `/`,
`/anon`, or `/anon/room`, and refuses one dialed anywhere else, `/anonymous`
included. The empty prefix, `public = ""` (or `--auth-public ''`, or
`MOQ_AUTH_PUBLIC=` set but empty), opens everything and is for development only.
A wildcard such as `anon/**` or `**` is refused at startup. With
`--auth-url` the anonymous rules live on the server instead
(`moq auth serve --public-*`).

## mTLS

`listen.tls.root` verifies a client certificate chain at the handshake, and a
bad chain fails there. What the certificate admits is the server's decision:
the relay reports it in the request and enforces the grant it gets back.
`moq auth serve` grants a certificate only what `--mtls-publish` and
`--mtls-subscribe` name, nothing by default, unless a rule in its config file
scopes that certificate (below). Public rules ignore certificates,
so `--auth-public` with a client CA refuses to start. The QUIC listener and
every `tls://` listener (`listen.tcp.tls`, and the HTTPS port's `tls://`) verify
client certificates under `listen.tls.root`; plain HTTPS verifies them under
`web.https.root`. A relay with neither a QUIC nor a `tls://` TCP listener
refuses `listen.tls.root`.

Cluster peers are admitted the same way, so a mesh runs
`moq auth serve --mtls-publish '' --mtls-subscribe '' --mtls-link peer` (or a
server granting its cluster CA everything with `link: "peer"`); see
[Clustering](/bin/relay/cluster). `--mtls-link peer` marks every certificate as
another relay; leave it off when certificates identify clients. Without a
link, a certificate is a client's: it routes like one and sees
[hidden](/concept/moq-lite#hidden-broadcasts) routes only by asking.
`--mtls-link upstream` also marks them
[upstream](/bin/relay/cluster#upstream-links). Changing the link role ends each
live mTLS session at its next re-check (the `--revalidate` cadence or a
`moq auth revalidate` push), so the mesh redials once.

```toml
[listen.tls]
root = ["/etc/moq/peer-ca.pem"]

[connect.tls]
cert = "/etc/moq/relay.pem"    # presented on outbound dials and to an https:// auth server
key = "/etc/moq/relay.key"
```

The request's `tls.chain` lists the SHA-256 of the leaf and of each certificate
the leaf provably descends from, nearest first, ending at the root the listener
verified it against (`listen.tls.root`, or `web.https.root` on the HTTPS
listener) whether or not the client sent that root. Only a certificate whose
key signed a link up from the leaf is listed, so a client cannot claim an
intermediate by sending it, and the relay refuses a chain too tangled to trace
rather than report the leaf alone. A rule can scope a leaf, an intermediate,
or a whole root. A hash names one certificate, not a key: a cross-signed CA
has a hash per certificate it was issued as, so revoke each one. When two
certificates sit equally near the leaf, the order the client presented its
chain in decides which rule applies.

`moq auth serve` takes an optional TOML file holding every flag under its
dotted key; a flag given on the command line wins. Only the file holds
per-certificate rules, keyed by any hash in `tls.chain`. The rule naming the
certificate nearest the leaf applies: it can set `publish` and `subscribe`
(each a prefix list, or `{ path = [...], rate = bps }` with a
[cap](#bitrate-caps)), `link` (`peer`, `upstream`, or `none`), and `tier`,
and each field it omits takes the server-wide value. Its prefixes replace the
shared ones, so a rule with empty lists revokes. A certificate no rule names
gets `--mtls-*`. The server watches the file: an edit takes effect at each
session's next re-check, and one that fails to load keeps the last valid
config and logs an error. Listener settings apply on restart.

```toml
# moq auth serve /etc/moq/auth.toml
revalidate = "1m"
expires = "1d"

[mtls]
publish = [""]
subscribe = [""]
link = "peer"                  # cluster CA: every other certificate is a relay

[mtls.certificates.3f2a...]    # an affiliate's intermediate CA: everything it issued
publish = { path = ["affiliate-a"], rate = 20000000 }
subscribe = ["affiliate-a"]
link = "none"
tier = "affiliate-a"

[mtls.certificates.9c41...]    # one revoked leaf under it
publish = []
subscribe = []
```

## Auth server

Upgrade auth servers older than 0.22.0 before relays when adopting the `webtransport`, `tls`, or `embedded` transport value.
WebTransport sessions report `webtransport`; native QUIC sessions report `quic`.
`tls://` sessions report `tls`; plaintext `tcp://` sessions report `tcp`.
A `moq auth serve` older than 0.22.0 answers 422 to a request naming a transport it predates,
such as `webtransport` or `tls`, which the relay refuses. From 0.22.0, parsers read an unrecognized
transport name as `unknown`, so admission then depends on how your policy treats `unknown`.
Update any policy keyed on `tcp` for stream links to handle `tls` too.

`moq auth serve` is the reference auth server, answering the contract above.

```bash
moq auth serve --listen 127.0.0.1:4440 \
  --key-dir /etc/moq/keys \
  --public-subscribe anon --public-publish anon \
  --mtls-publish '' --mtls-subscribe '' --mtls-link peer \
  --tier edge --expires 1d --revalidate 1m --limits-remote 64
```

What a session presents decides what is checked. Every credential is either
evaluated or refused: nothing is ignored, and no two are combined.

| Presented | `--auth-public` | `--auth-url` to `moq auth serve` |
| --- | --- | --- |
| nothing | the public rules | `--public-*`, or refused |
| a JWT | refused | verified, or refused |
| a certificate | never requested: a client CA refuses to start | its rule, else `--mtls-*`, or refused |
| a JWT and a certificate | never requested | refused |

A JWT is verified against `--key FILE`, `--key-dir DIR`, or `--key-set FILE`
(by `kid`, re-read when the file changes so rotation needs no restart) and authorized at the
dialed path, as in [Path matching](#path-matching). A bad token is refused; it
never falls through to the anonymous rules. A JWT presented with a certificate
is refused too, because neither can safely win, so a peer presents
`cluster.token` or a certificate, not both.

Nothing is re-checked or closed by default: a session lives until its token's
`exp` or its certificate's notAfter. `--expires D` bounds a grant with no bound
of its own. `--revalidate D` has the relay re-check each grant on that cadence
(at least `1s`, the finest the grant's whole seconds write), and needs
`--expires` so an outage still has a bound. Without `--revalidate`,
rotating or deleting a key does not close live sessions.

`--limits-token N` and `--limits-remote N` cap live sessions per token and per
remote address. They need `--revalidate`, and are a nuisance limit, not a
security boundary: approximate across relay crashes and server restarts, and
they gate admission without revoking.

`--listen unix:///run/moq-auth.sock` serves a socket, the same URL a relay's `--auth-url` names. Binding anything but a
loopback address needs `--listen-secret FILE`: every request must then carry
the file's secret as its HTTP Basic password, so only relays can record
sessions and fill the session limits. A relay sends it
from its URL, `--auth-url https://relay:<secret>@auth.example.com/` (percent-encode
reserved characters), through the TLS proxy in front of the server. `--listen-secret`
also guards a loopback listener. See `moq auth serve --help` for the rest.

### Migrating from the relay flags

The 0.14 relay's auth flags moved to `moq auth serve`, and the relay points
`--auth-url` at it. A relay without a server keeps `--auth-public PREFIX`.

| 0.14 relay flag | `moq auth serve` |
| --- | --- |
| `--auth-key FILE` | `--key FILE` |
| `--auth-key-dir DIR` | `--key-dir DIR` |
| `--auth-public PREFIX` | `--public-publish PREFIX --public-subscribe PREFIX` |
| `--auth-public-publish` / `--auth-public-subscribe` | `--public-publish` / `--public-subscribe` |
| `--auth-public-api URL` | your own server answering the contract |
| `--auth-mtls-tier LABEL` | `--tier LABEL` (one tier per server) |
| `listen.tls.root` alone admitting a peer unscoped | `--mtls-publish '' --mtls-subscribe '' --mtls-link peer` |
| `--auth-api` (token or proxy mode), `Cache-Control` | `--auth-url` pointed at any server answering the contract; `revalidate` and `expires` in the grant |
| `--auth-domain` | your server reads `host` (present over plaintext too) and decides |

Both on one host:

```bash
moq auth serve --listen 127.0.0.1:4440 --key-dir /etc/moq/keys --public-subscribe anon
moq-relay --auth-url http://127.0.0.1:4440/
```

### In process

An application that [embeds](/bin/relay/#embed) the relay can decide
admissions itself, without the HTTP: leave `[auth]` empty and take
`relay.admissions()` before `run`. Each `Admission` carries the same
`moq_auth::Request` a server would read, and is answered with a lease or a
refusal. Pass the shared `moq_auth::Refusal` in `auth::Error::Refused` to
`Admission::refuse`, using the same verified-root rule as an HTTP server.
A fixed lease never changes; a `lease::Producer` the application keeps
re-checks, updates, and revokes on its own clock. Revoking a connection's
lease with `lease::Reason::Reconnect` asks the session to move to a fresh one
instead, such as when a bound on its lifetime is reached or its credential must
be presented again, and `revoke` returns `Reconnect` as the lease's end unless
the session closed it first, in which case it returns the session's reason.
While the connection credential is still in the session, the relay sends a
GOAWAY pointing back at itself and keeps serving the session on its current
grant, as a shutdown drains it, until the client
leaves or the drain deadline passes: `drain_timeout` from the revocation, or
the deadline of a shutdown already under way. At a zero `drain_timeout` the
session closes at once with `GoawayTimeout`, likely before the GOAWAY reaches
the client. A `moq-lite-03` session cannot carry a GOAWAY, so it is held
to the same deadline and then closed, as in a shutdown drain. The connection
grant's `expires` does not cut that drain short, though a request token's grant
still ends its request at its own `expires`. Once the connection credential has
left the session, for example because its grant expired while in-band
credentials kept the session open, a later `Reconnect` on it drains nothing.
Through any drain, a reconnect's or a shutdown's, every credential but one
that asked for the reconnect stays enforced: a narrower grant applies at once,
one that is revoked, expires, or stops covering the session is withdrawn at
once, the session closes once none covers it, and a verdict on an in-band token
still attaches it.
Revoking an in-band credential's lease with `Reconnect` withdraws only that
credential, as any other reason does, unless it is the last credential holding
the session, which then drains the same way. Otherwise the relay closes the
session at the grant's `expires`, and a connection whose admission is still
unanswered at its `listen.timeout` handshake deadline is closed; a token
presented in band is refused after ten seconds. `Admission::attached()` marks a token presented
[in band](#in-band-renewal) for a session already admitted under the same id,
so count sessions only on the others. See
[docs.rs/moq-relay](https://docs.rs/moq-relay) and
[moq-auth](/lib/rs/moq-auth).

### Embedded transports

An application that accepts sessions on a transport of its own and hands them
to the relay builds each request with `Auth::request` and
`moq_auth::Transport::Embedded`, so the server sees `"transport": "embedded"`.
When that transport authenticates the peer by something other than an X.509
certificate, such as a public key its handshake proved, the application puts
it in `identity` in whatever text form the transport names keys. The relay's
own listeners never set it, so it is never client-chosen: it is as verified as
the transport that reported it. Like a certificate, it admits nothing by
itself: a custom auth server or an in-process `Admission` keys policy on it.
A session handed to `Connection::accepted` (with the `test-support` feature)
carries both the same way: `Accepted::new(handshake, transport)` and
`.with_identity(identity)` put them in the request built from its SETUP.
The reference server, `moq auth serve`, ignores `identity`. `Auth::admit`
passes it to the server, or to the `Admission`, unchanged.

A server that predates `identity` ignores it. One that predates `embedded`
reads it as `unknown` from 0.22.0 and refuses it before then, as
[Auth server](#auth-server) describes, so upgrade a server before relying on
either fact in its policy. `@moq/auth` parses `identity`, but its `Transport`
union lacks `embedded` until the next API-breaking release, so a TypeScript server
reads such a session as `unknown` and tells it apart by `identity` when one is set.

## Stream listeners

The plaintext TCP and Unix-socket listeners are admitted exactly like QUIC:
the path and query ride the `SETUP` (`tcp://127.0.0.1:4444/room?jwt=...`) and
reach the auth server with `transport` set to `tcp` or `unix`. A `tls://` link
(below) reports `tls`, so a policy keyed on `transport == "tcp"` for cluster
links over TLS now sees `"tls"`. A Unix socket can also require a specific uid,
gid, or pid:

```toml
[listen.unix]
bind = "/run/moq/internal.sock"
allow.uid = [1001]
```

Bind plaintext TCP to loopback or a private interface; it carries no peer
identity. The Unix socket is created mode `0666`, so gate it with a restrictive
parent directory or an allowlist.

`listen.tcp.tls = true` serves the TCP listener over TLS instead, for `tls://`
dials such as [cluster links](/bin/relay/cluster#tls-links). It asks for a
client certificate as the QUIC listener does, under the same `listen.tls.root`,
so a peer on it presents a certificate or a token.
The HTTPS listener (`web.https`) accepts `tls://` too, with no setting: a
ClientHello that offers a moq ALPN is served the listen certificate and the
same client-certificate request, while every other connection keeps
`web.https.cert`.
