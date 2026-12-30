---
title: Authentication
description: Path-scoped authorization for moq-relay using JWTs, mTLS, or a custom auth server
---

# Authentication

See the [Authentication Guide](/guide/auth) for end-to-end app patterns, custom webhook code, multi-tenant path layouts, and live token rotation.

A relay authorizes every session in one of two ways (setting both or neither fails at startup; embedded relays can also decide [in process](#in-process)):

| Option | Behavior |
| --- | --- |
| `--auth-url` | POSTs every session event to an auth server (`moq auth serve` or your own service) and enforces the returned grant. |
| `--auth-public` | Static anonymous grant rooted at `/` for development or public paths. Refuses a token sent in `SETUP` and ignores `?jwt=`; neither it nor a client certificate widens the grant. |

A grant specifies which **path prefixes** a session may publish and subscribe to under a `root`. A session cannot see or reach anything outside its grant.

## The contract

With `[auth] url`, the relay POSTs JSON to your auth server on each session event:

- **`connect`**: carries session metadata (`id`, `node`, `relay`, `transport`, `path`, `query`, `token`, `host`, `server_name`, verified `tls` chain, or embedded `identity`). Return `2xx` with a JSON grant to admit, or `401`/`403` (optionally `{"reason": "refused"|"forbidden"|"expired"|"malformed"|"limit", "detail": "...", "root": "...", "tier": "..."}`) to reject. `"limit"` says the credential or address has too many live sessions: sessions close with `TOO_MANY_REQUESTS` and HTTP requests get `429`. A token presented in band is retried with backoff, and so is a client's first connect closed with `TOO_MANY_REQUESTS`; any other refusal of a first connect stops the client, so your app decides when to try again.
- **`attach`**: an additional credential presented [in band](#in-band-renewal) on a live session.
- **`revalidate`**: periodic re-check on the grant's `revalidate` interval (requires `expires`). Returning narrower or wider prefixes resizes the live session in place; returning `401`/`403` revokes that credential. An outage keeps it until `expires` while the relay retries. Under a grant with that interval, also sent when a session [starts or stops publishing](#publisher-caps).
- **`end`**: sent on close with duration, close reason, and byte counts.

If your server or a proxy in front of it checks the relay's own Basic secret, answer a wrong one with `401` and `WWW-Authenticate: Basic`. The relay then treats your server as unavailable instead of refusing the client: new sessions fail and count as `unavailable`, while live ones stay until `expires`. Leave that header off when you reject a client's credential, or the relay keeps its live session.

The `node` field in requests and [`/sessions`](/bin/relay/http#get-sessions) is `cluster.node`, or `""` when unset. It no longer uses `stats.node`.

A grant JSON object sets `publish` and `subscribe` prefix lists (optionally with [bitrate caps](#bitrate-caps) or `exclude_hidden`), plus optional `root`, read-only `mounts`, `expires`, `revalidate`, stats `tier`/`label`/`publisher`, [`metadata`](#connection-metadata), and `link` (`"peer"` or `"upstream"`, for other relays only). Use [`moq-auth`](/lib/rs/moq-auth) (Rust) or [`@moq/auth`](/lib/js/auth) (TypeScript) to parse requests and build valid grants.

Protect [stats broadcasts](/concept/stats#relay-broadcasts) with explicit grants. Starting in 0.23, the relay treats `.stats` like other hidden paths. Before a mixed rollout with 0.22, keep client publishers off every stats prefix so they cannot forge an older relay's broadcasts. Use separate namespaces, or `"publish": {"path": [""], "exclude_hidden": [""]}` to deny hidden paths beneath a broad publish grant. Only grant stats reads to trusted consumers. A metering exclusion changes no permissions.

`publisher` is an opaque ID copied into the live ingress `publishers` list in relay stats for each broadcast path. It is independent of `label`, is limited to 128 UTF-8 bytes, and is updated in place when a revalidation returns a different value. Relays before 0.23 refuse a grant that names it. Upgrade relays before auth servers emit it, or check the request's `relay` and send it only to a release that reads the field.

```toml
[auth]
url = "http://127.0.0.1:4440/"
```

Remote auth URLs must use `https://` (loopback allows `http://`, local sockets allow `unix://`). Set `auth.root` to trust a private CA.

### Tunnel rights

A grant can also set `dial` and `accept`, prefix lists for opening and accepting 1:1 tunnels:

```json
{ "dial": ["svc"], "accept": ["alice/shell"] }
```

They take effect on a relay that has [tunnels](/bin/relay/cluster#tunnels) enabled, on `kixel-00-wip` connections. Any other carries none, so there they change nothing.

- No verb implies another. Tunnel rights alone admit a session, unless its `SETUP` declares a publisher or subscriber role.
- `dial` and `accept` take bare prefixes (`svc`, not `svc/**`) and no bitrate cap.
- Relays up to 0.22.4 do not know these fields: 0.22 releases refuse a grant naming one, and older ones ignore it. Send them only when the request's `relay` names a release that has them.
- Taking a path away on `revalidate` cuts the tunnels open on it, unless another credential of the connection still covers them, so renewing a token cuts none.
- Only your own auth server or an embedded decider can grant these, not JWT claims, key scopes, `moq auth serve`, or `--auth-public`.

### Push rights

`push` and `listen` are prefix lists for sending tracks to one listener and for receiving them. A pusher claims no path, so it can be untrusted:

```json
{ "push": ["inbox"], "listen": ["alice/inbox"] }
```

They count only on a connection that carries [pushes](/bin/relay/cluster#pushes). A MoQ session has none, and one granted nothing else is refused.

- They take bare prefixes and no bitrate cap, and no verb implies another.
- JWT claims and key scopes can grant these rights, as in `moq auth sign --push inbox`.
- Relays 0.22.0 through 0.22.6 refuse the entire grant if it includes either field. Earlier relays ignore them. Upgrade relays, auth servers, and verifiers before granting these rights. `moq auth serve` does not check relay versions.

### Connection metadata

A grant can say who the connection belongs to, as text entries your auth server chooses:

```json
{ "dial": ["svc"], "metadata": { "user": "alice", "session": "00ff" } }
```

Whoever accepts a [tunnel](/bin/relay/cluster#tunnels) receives the entries of the connection that dialed it, and whoever listens for a [push](/bin/relay/cluster#pushes) those of the connection that sent it. Every relay on the way writes a tunnel's to its debug logs as it opens and ends. No relay interprets them or adds its own, and a client that sends any itself is refused.

- Never put a credential in metadata, such as a bearer token or private key: services and logs would hold something they could use. Send the token's ID or the facts it proved.
- Missing metadata means the connection is unidentified. A service never reads it as internal or trusted.
- It is the word of the relays on the way. A connection granted `link` and `dial` says who dialed for others, and one granted `link` and `push` who pushed, so never grant either pair to one you do not believe.
- Copy the request's `id` in to match a tunnel's logs on every relay to the connection that opened it.
- Trim it before answering: at most 64 entries and 4,096 UTF-8 bytes of keys and values, with no empty key or control character. Anything else refuses the session, and on `revalidate` ends that credential, media included.
- When several credentials cover a tunnel by `dial`, or a push by `push`, it carries the metadata of the one the client presented last. `revalidate` changes only new tunnels and pushes.
- Relays up to 0.22.4 do not know this field, and 0.22 releases refuse a grant with it. Check the request's `relay` before sending it.

### Publisher caps

A session with no declared role may publish but often only watches, so counting sessions over-counts publishers. Requests carry `publishing` instead:

| `publishing` | The session |
| --- | --- |
| absent | has never published |
| `true` | holds at least one broadcast or claim |
| `false` | published before and has stopped |

Under a grant with `revalidate`, the relay also sends one when a session's first broadcast starts and when its last one ends. Without it, only the `end` says whether the session published. To cap a tenant's concurrent publishers, grant `revalidate` and keep the set of session `id`s that are publishing:

1. On an `attach` or `revalidate` with `true`, add the `id` if there is room. If not, answer `403` to end the session, or a grant without `publish` to let it keep watching.
2. On any event with `false`, or an `end` without `auth`, remove the `id`. An `end` with `auth` is one token's: with `true`, leave the set as it is.

- Decide from what the *other* sessions hold, whichever value arrives. Narrowing a session ends its broadcasts, which sends `false`. If you grant `publish` back while the tenant is still full, the client publishes again and the cycle repeats.
- When a place frees up, a narrowed session gets it at its next `revalidate`, or right away if you [push](#push) one.
- The broadcast is live while your server decides, so a session past the cap can publish for one round trip.
- Every broadcast counts, including the `.echo` feedback a player sends.
- A session holding several [in-band tokens](#in-band-renewal) sends one `revalidate` per token. Narrow each, since the session may publish what any of them grants.
- A client that starts and stops rapidly cannot flood your server. Each token has one `revalidate` in flight, the next waits for its answer and carries only the latest state, and during an outage they wait for the retry backoff.
- Cluster links never carry the field, and neither do relays that predate it.

An [embedded](#in-process) decider hears the same changes from `lease::Producer::publishing_changed()`, whatever it granted.

### Push

Trigger immediate revalidation on a relay without waiting for the scheduled cadence. Change what your auth server answers first: this only makes the relay ask again, so an unchanged answer changes nothing.

```bash
curl -X POST 'http://127.0.0.1:9101/sessions/revalidate?id=00ff'
# or via CLI:
moq auth revalidate --internal-url http://127.0.0.1:9101 --prefix demo
```

See [`/sessions`](/bin/relay/http#get-sessions) for filter parameters.

## Tokens

With `moq auth serve`, generate a key pair, sign short-lived JWTs on your backend, and give the relay's auth server only the public key:

```bash
# Generate an asymmetric key pair (HMAC, RSA, ECDSA, and EdDSA all supported)
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk

# Mint a token: publish rooms/123/alice.hang, subscribe to anything in rooms/123 (default 1h TTL)
moq auth sign --key private.jwk --root rooms/123 --publish alice.hang --subscribe '' > alice.jwt

# Verify locally
moq auth verify --key public.jwk --in alice.jwt

# Run the reference auth server
moq auth serve --key public.jwk   # or --key-dir /etc/moq/keys/ or --key-set keys.jwks
```

Pass the token via `--connect-token <token>` (or `tokens: [token]` in JS / bindings) so it rides `SETUP`, or via `?jwt=<token>` in the URL. Do not configure both on a caller URL. A caller-configured URL carrying even an empty `?jwt=` is rejected alongside non-empty tokens. While a client also offers versions before `moq-lite-07` (the default), the first token configuration may go in the URL query internally, where a proxy can log it. Offer only `moq-lite-07` to avoid that, such as with `--connect-version moq-lite-07`. Peer-supplied GOAWAY redirects may carry their own `?jwt=` alongside configured tokens. To limit what a leaked signing key can mint, scope it at generation with `--publish`, `--subscribe`, `--push`, or `--listen`, such as `moq auth generate --root rooms/123 --publish '' --subscribe ''`. `--root` alone scopes nothing.

A broadcast outside the publish grant is withheld while the session stays up. On `moq-lite-07` (the default), where a client learns its grant, it also logs an error naming the broadcast, `moq import` and `moq transcode` exit non-zero for an uncovered explicit publish, and optional `--echo` feedback logs a warning and keeps `moq play` or `moq export` running.

### In-band renewal

On `moq-lite-07` (the default), clients can present fresh JWTs over a live session before their current token expires, or add extra path permissions without reconnecting:

- Update `Connection::tokens()` (Rust/bindings) or `connection.tokens` / `connection.auth.peek()?.add(token)` (JS).
- A session's effective permissions are the union of its active tokens within its initial `root`.
- Expiring or revoked tokens drop only the streams that lose access; other valid tokens keep the session alive.

### Claims

| Claim | Meaning |
| --- | --- |
| `root` | Base path (optional). |
| `publish` | Prefixes allowed to publish under `root` (`""` = everything; omitted = none). |
| `subscribe` | Prefixes allowed to subscribe to under `root`. |
| `push` | Prefixes allowed to push tracks under `root` (over `kixel-00-wip`). |
| `listen` | Prefixes allowed to listen for pushed tracks under `root` (over `kixel-00-wip`). |
| `exp`, `iat`, `nbf` | Standard JWT timestamps (`exp` closes or drops the grant at expiry). |
| `jti` | Optional token ID (`moq auth sign --id`) for revocation tracking. |
| `iss`, `sub` | Accepted and ignored. |

Unknown JWT claims are rejected so a typo cannot silently widen a grant.

### Bitrate caps

Cap a session's publish or subscribe bandwidth (in bits per second) by replacing a prefix array with `{ "path": ["alice"], "rate": 8000000 }` in a token or grant. Each direction allows a 1-second burst.

### Path matching

Grants are path prefixes relative to `root` (`foo` covers `foo` and `foo/bar`, not `foobar`; `""` covers everything). Wildcards like `*` or `**` are rejected in CLI flags and relay config. Each list in a token, key scope, or grant holds at most 1,024 prefixes; a longer one is refused, as is a prefix over 4,096 bytes or a token over 1 MiB.

A client's dialed URL path sets its **session root**; all broadcast names are relative to it. For a grant allowing `demo`:

| Dialed URL path | Session root | Effective grant |
| --- | --- | --- |
| `/demo/bar` | `demo/bar` | everything (`""`) |
| `/demo` | `demo` | everything (`""`) |
| `/` | `""` | `demo` |
| `/other` | refused | |

| `root` | `publish` | `subscribe` | Effective publish | Effective subscribe |
| --- | --- | --- | --- | --- |
| `demo` | `my-stream` | `""` | `demo/my-stream` | `demo` |
| `demo` | (none) | `""` | nothing | `demo` |
| `""` | `""` | `""` | everything | everything |

Libraries: [`moq-auth`](/lib/rs/moq-auth) (Rust) and [`@moq/auth`](/lib/js/auth) (TypeScript).

## Anonymous access

For development or public broadcasts without an auth server:

```toml
[auth]
public = "anon"                       # publish + subscribe under anon/

# Or split permissions:
# public_subscribe = ["anon", "demo"]
# public_publish = ["anon"]
```

Use `public = ""` only in local development. With `--auth-url`, configure anonymous paths on the auth server (`moq auth serve --public-*`) instead.

## mTLS

Verify client certificates by setting `listen.tls.root` (or `cluster.listen.root` for a dedicated peer port), then map certificates to grants in your auth server:

```toml
# relay.toml
[listen.tls]
root = ["/etc/moq/peer-ca.pem"]

[connect.tls]
cert = "/etc/moq/relay.pem"
key = "/etc/moq/relay.key"
```

Set default rights in `[mtls]` or with flags such as `--mtls-publish '' --mtls-subscribe '' --mtls-link peer` for a relay mesh. Per-certificate rules also accept `push` and `listen` alongside `publish`, `subscribe`, `link`, `tier`, and `revoked`. In the TOML file watched by `moq auth serve`, key each certificate rule by its SHA-256 fingerprint.

**To revoke a certificate, replace its rule table with only `revoked = true`.** The server refuses any verified chain containing that leaf, intermediate, or root, even if the `[mtls]` defaults change. A table that combines `revoked = true` with grant fields is rejected, so an auth reload keeps the last valid policy and the old grant remains active until the table is fixed. A relay that reports only the leaf allows only leaf revocation. With `--revalidate`, live sessions pick up a change at their next revalidation. Otherwise, call `moq auth revalidate` to ask the relay to re-check live sessions.

Otherwise, the rule nearest the leaf wins. Omitted roles inherit the server-wide defaults. Existing rules with `publish = []` and `subscribe = []` still deny access when they win and no other roles grant access.

Upgrade the auth server before adding `revoked`. Older versions reject the unknown key and keep the previous policy on reload. Replace the example fingerprints with your own.

```toml
# moq auth serve /etc/moq/auth.toml
revalidate = "1m"
expires = "1d"

[mtls]
publish = [""]
subscribe = [""]
link = "peer"

[mtls.certificates.3f2a...]    # Scope an intermediate CA or specific leaf
publish = { path = ["affiliate-a"], rate = 20000000 }
subscribe = ["affiliate-a"]
link = "none"
tier = "affiliate-a"

[mtls.certificates.9c41...]    # Revoke a single leaf certificate
revoked = true
```

`link` marks another relay, and nothing else. It raises the session to peer limits, shows it hidden routes, drains it after clients, and, with `dial` or `push`, trusts it on who opened the tunnels or sent the pushes it carries for others. `--mtls-link` covers every certificate, so a device that is not a relay needs its own rule with `link = "none"`.

The relay checks a client's certificate chain once, at the handshake, and every admission on that connection uses the result. `tls.chain` lists the SHA-256 hashes from the leaf up to your root, and `tls.expires` is when the first of them ends (the root's own dates don't count). The relay refuses anything new on the connection from that moment, and `moq auth serve` ends the session's grant then too.

## Auth server

`moq auth serve` is the ready-to-run reference auth server:

```bash
moq auth serve --listen 127.0.0.1:4440 \
  --key-dir /etc/moq/keys \
  --public-subscribe anon --public-publish anon \
  --mtls-publish '' --mtls-subscribe '' --mtls-link peer \
  --tier edge --expires 1d --revalidate 1m --limits-remote 64
```

| Presented | `--auth-public` | `--auth-url` to `moq auth serve` |
| --- | --- | --- |
| nothing | the public rules | `--public-*`, or refused |
| a JWT | refused | verified, or refused |
| a certificate | never requested: a client CA refuses to start | its rule, else `--mtls-*`, or refused |
| a JWT and a certificate | never requested | refused |

- Keys in `--key`, `--key-dir`, or `--key-set` reload automatically when files change.
- A bad JWT is always refused; it never falls back to `--public-*`. A JWT and client certificate cannot be combined on one session.
- `--expires D` bounds grants without an expiry of their own; `--revalidate D` (minimum `1s`, requires `--expires`) re-checks live grants on that cadence; `--limits-token N` and `--limits-remote N` (require `--revalidate`) cap concurrent sessions per token and per remote address. With either limit set, one session may also hold at most 32 attached tokens.
- `--listen unix:///run/moq-auth.sock` serves over a Unix socket. Bind non-loopback addresses with `--listen-secret FILE` (sent by the relay as HTTP Basic password in `--auth-url https://relay:<secret>@auth.example.com/`). It serves plain HTTP, so put a TLS-terminating proxy in front of it for a relay on another host.
- Run `moq auth serve --help` for all options.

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
| `--auth-mtls-tier LABEL` | `--tier LABEL` (one tier per server on CLI, or per-certificate `tier` in TOML) |
| `listen.tls.root` alone admitting a peer unscoped | `--mtls-publish '' --mtls-subscribe '' --mtls-link peer` |
| `--auth-api` (token or proxy mode), `Cache-Control` | `--auth-url` pointed at any server answering the contract; `revalidate` and `expires` in the grant |
| `--auth-domain` | your server reads `host` (present over plaintext too) and decides |

Both on one host:

```bash
moq auth serve --listen 127.0.0.1:4440 --key-dir /etc/moq/keys --public-subscribe anon
moq-relay --auth-url http://127.0.0.1:4440/
```

### In process

An application [embedding `moq-relay`](/bin/relay/#embed) can leave `[auth]` empty and consume `relay.admissions()` directly in Rust, answering each `moq_auth::Request` with a fixed or dynamically updated `lease::Producer` without HTTP overhead.

### Embedded transports

Embedders accepting sessions on custom transports build requests with `moq_auth::Transport::Embedded` and an optional transport-verified `identity` string, which custom auth servers or in-process deciders can key policy on.

## Stream listeners

Plaintext TCP (`[listen.tcp]`), TLS TCP (`listen.tcp.tls = true`, also accepted on `[web.https]`), and Unix sockets (`[listen.unix]`) go through the exact same auth contract as QUIC (`transport` is `tcp`, `tls`, or `unix`). Unix sockets can additionally allowlist peers by OS credentials:

```toml
[listen.unix]
bind = "/run/moq/internal.sock"
allow.uid = [1001]
```

Bind plaintext TCP to loopback or a private network, and protect Unix sockets with restrictive parent directory permissions or `allow.*`.
