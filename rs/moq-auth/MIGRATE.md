# Migrating moq-auth

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### `lease::Producer::update` returns whether it installed the grant

`lease::Producer::update` returns `bool` instead of `()`: `true` once the grant is
installed, `false` when the lease had already ended. `true` does not mean the lease is
still open. Discard it with `let _ =` where a unit value is expected, such as a match arm.

### Certificate rules are typed grants or revocations

`serve::Rule` is now `Rule::Grant(CertRule)` or `Rule::Revoked`. Match the enum
before reading grant fields and construct grants through `CertRule`. The flat TOML
table remains compatible for valid files. `revoked = false`, or `revoked = true`
beside any grant field, is rejected instead of silently discarding the grant. To
revoke a rule, replace the whole certificate table with `revoked = true`. A mixed
table is rejected during reload, so the previous valid grant remains active until
the file is corrected.

### Directional keys and end details

`Key` and `KeySet` are replaced by directional types. Keep a JSON Web Key in the
inspectable `Jwk` DTO, then call `Jwk::into_signing()` for a private or HMAC
signer, `Jwk::into_verifying()` for a verifier, or
`SigningKey::verifying()` to derive the public verifier. Use `VerifyingSet` for
multi-key verification. A `VerifyingKey` strips asymmetric private parameters,
and a verifier set has no signing operation. Update `Key::generate`,
`Key::sign`, and `Key::verify` callers to `SigningKey::generate`,
`SigningKey::sign`, and `VerifyingKey::verify`.

`Request::detail` moved to `Event::End { detail, .. }`. The HTTP JSON remains a
top-level `detail` field, so no wire migration is needed. Match the event before
reading its detail and omit it for connect, attach, and revalidate events.

`SigningKey::verifying` retains an HMAC secret because HMAC has no public half. A
public export still means an asymmetric public key, so `Jwk::public` and
`VerifyingSet::public` refuse HMAC keys with `KeyError::NoPublicKey`. Do not publish
an HMAC verifier as a JWKS endpoint.

JWK sets are verification inputs and every entry must permit `verify`. A sign-only
entry is rejected while loading the set. Remove it or add verification permission
before passing the set to `Server::new` or `VerifyingSet`.

`serve::Server::new` reads and validates every configured key file, JWK set, and
`.jwk` entry in a key directory. Fix the path named by
`KeyError::InvalidFile { path, reason }` before starting the server. A later
policy update logs a bad key source but still applies unrelated policy changes.
During key reloads an invalid file is removed from the active cache and logs its
path and reason, while request refusals remain opaque.

### Tokens, key scopes, and grants write bare prefixes

Upgrade readers to at least 0.22 before deploying 0.23 writers. In `publish`,
`subscribe`, and `publish.exclude_hidden`, `alice` covers the whole `alice` subtree
and `""` covers everything under the root. Earlier readers interpret those as exact paths.

0.22 and 0.23 read both spellings. Existing tokens and keys still work. Before 0.24,
replace `alice/**` with `alice` and `**` with `""` in key scopes and auth server responses,
and reissue any tokens with those spellings that will still be valid then.

## 0.2 -> 0.22

### Auth roles are prefixes, with an optional bitrate cap

`Claims` hold `publish` and `subscribe`, and `Grant` its `subscribe`, as `Access { path:
Prefixes, rate: Option<Rate> }`; `Grant::publish` is a `Publish` holding the same `path`
and `rate` plus `exclude_hidden: Prefixes`, beneath which the session publishes no hidden
path. `Scope` and `Permissions` hold `Prefixes`. Read a role's paths through
`.path`, as in `claims.publish.path.matches(path)`; `Permissions` reads directly, as in
`permissions.publish.matches(path)`. `Claims::with_publish` and `with_subscribe` take
`Prefix` items, and `Grant::new` and `Permissions::new` take `impl Into<Prefixes>`.

moq-auth re-exports `moq_net::{InvalidPrefix, Prefix, Prefixes}` instead of
`moq_pattern::{InvalidPattern, Pattern, Patterns, Segment, Specificity}`, and
`Error::Pattern` is `Error::Prefix`.

Each member is a path prefix covering its subtree: `alice` now covers `alice/cam` too,
where 0.2.4 read it as one broadcast. `alice/**` and `**` still parse, as `alice` and the
empty prefix `""`, and 0.22 writes prefixes in that form, so 0.2.4 verifiers read the same
subtree. A token, key scope, or grant holding any other wildcard (`*/chat`, `cam-*.hang`)
is refused; mint it again with prefixes. Legacy `put`/`get` tokens keep their meaning.

A role may carry a cap in bits per second, written `{"path": ["alice"], "rate": 8000000}`:
build it with `Access::new(prefixes).with_rate(Rate::from_bps(bps)?)` (a grant's publish role
with `Publish::new(prefixes).with_rate(...)`) or
`Claims::with_publish_rate`/`with_subscribe_rate`. moq-auth 0.2.4 refuses a capped role, so
upgrade verifiers before minting one.

```rust
// 0.2.4
let claims = Claims::default().with_root("room").with_publish([Pattern::subtree("alice")?]);
// 0.22
let claims = Claims::default().with_root("room").with_publish(["alice".parse()?]);
```

### Grants name a link, and refuse fields they do not know ([#8933](https://github.com/moq-dev/moq/pull/8933), [#4816](https://github.com/moq-dev/moq/pull/4816), [#10554](https://github.com/moq-dev/moq/pull/10554))

`Grant::peer: bool` is `Grant::link: Option<Link>`: `Link::Peer` for a cluster peer, and the
new `Link::Upstream` for an upstream peer. The JSON writes `"link": "peer"` or
`"link": "upstream"` beside `"peer": true`, which a relay before 0.22 reads in its place (as a
plain peer, even for an upstream). Keep `"peer": true` beside any `link` until no older relay
runs; a grant naming a link with `peer` false is refused with `Error::InvalidGrant`.

A grant is read only from a JSON object, and a field outside `publish`, `subscribe`, `root`,
`mounts`, `expires`, `revalidate`, `tier`, `label`, `link`, and `peer` refuses the session.
Hidden exclusions nest under the publish role, `{"path": [...], "exclude_hidden": [...]}`,
written only when set, so a grant without them keeps the list a 0.2.x relay reads.
An auth server sends a field newer than the relay only when `Request::relay` (absent before
0.22) names a relay that reads it. A reply the relay cannot read or accept is a final
refusal, not an outage to retry.

### Requests carry attached credentials ([#7211](https://github.com/moq-dev/moq/pull/7211), [#8923](https://github.com/moq-dev/moq/pull/8923), [#9919](https://github.com/moq-dev/moq/pull/9919))

A relay can attach more tokens to a connection, each re-checked and ended on its own, so
`Event` changes:

- New `Event::Attach { auth }`, where `auth` is the attached credential's id. Its token is in
  `Request::token`; `query` keeps the connection's own.
- `Event::Revalidate` is `Event::Revalidate { auth: Option<String> }`, and `Event::End` gains
  `auth`, both `None` for the connection itself. Build `Event::Revalidate { auth: None }`, and
  match `Event::Revalidate { .. }`. `event.auth()` reads it from any event.

An auth server that refuses an unknown event, as 0.2.4's `serve::Server` does, must be
upgraded before relays that attach. `Client::attach(&connection, token)` drives an attached
credential's lease.

### Tokens, keys, and grants parse strictly, as `@moq/auth` does

A token's `exp`, `iat`, and `nbf`, and a grant's `expires`, refuse `null` and anything
but whole seconds from 0 to 18446744073: `"exp": null` no longer reads as never
expiring, and a negative or later time is refused rather than clamped. Omit a field to
leave it unset. An explicit `null` is also refused in a key's `kid`, `scope`, or EC/OKP
`d`, and a grant's `root`, `revalidate`, `tier`, or `label` (`"scope": null` loaded as an
unrestricted key); delete the field instead.

A token's `jti` must be a 1 to 128 character printable-ASCII string; it was read and
dropped, and is now `Claims::id`. A `key_ops` listing `encrypt` or `decrypt` is refused,
and `KeyOperation::{Encrypt, Decrypt}` are removed.

`Jwk::import`, `parse::<Key>()`, and a `KeySet` refuse a JWK whose `alg` or `crv` does not
match its `kty`, or one holding an empty base64url field; a set holding one such key fails
to load as a whole, so `moq auth serve --key-set` refuses to start. Fix the key's
`alg`/`crv`, and give every base64url field a value or drop the key from the set.

A `KeySet` refuses two keys sharing a `kid`. A JWK refuses a scope root with an empty
segment, such as `/demo`, and `Key::sign` and `Key::with_scope` fail with the new
`Error::InvalidRoot` on one. Give each key its own `kid` and spell roots without boundary
slashes (`room`, not `/room/`).

### `Key` and `KeySet` methods are renamed, and a `KeySet` is built with `new` ([#9001](https://github.com/moq-dev/moq/pull/9001), [#9919](https://github.com/moq-dev/moq/pull/9919), [#10684](https://github.com/moq-dev/moq/pull/10684))

- `Key::to_str` is `to_base64`, and `Key::to_public` is `public`.
- `KeySet::to_str` is `to_json`, `KeySet::to_public_set` is `public`, and `KeySet::find_key`
  is `find`.
- `KeySet`'s `keys` field is private: build a set with `KeySet::new(keys)?`, which fails with
  the new `KeyError::DuplicateKid` on two keys sharing a `kid`, and read it with `.keys()`.
- `KeySet::find_supported_key` is removed: filter `.keys()` yourself.

The encodings are unchanged.

### Request and claim structs are built with constructors ([#10684](https://github.com/moq-dev/moq/pull/10684))

`Peer`, `Scope`, `Token`, and `Permissions` are `#[non_exhaustive]`, so a struct literal no
longer compiles outside moq-auth. Build them with `Peer::new(name, fingerprint)` (then set
`chain`, `expires`, and `issuer`), `Scope::new(root, publish, subscribe)`,
`Token::new(kind, value)`, and `Permissions::new(publish, subscribe)`. `KeyMaterial` is
`#[non_exhaustive]` too, so a match on it needs a wildcard arm.

`Peer` gains `chain`: the SHA-256 of the leaf and of each certificate it provably
descends from, nearest first. Set it after `Peer::new`, usually to
`vec![fingerprint.clone()]` for a lone leaf. An auth server reading requests from an
older relay sees it empty and should read that as the leaf alone, as
`serve::Policy` does.

```rust
let mut peer = moq_auth::Peer::new(name, fingerprint.clone());
peer.chain = vec![fingerprint];
```

### Times are `kio::clock::Wall`, and `Grant` reads the ambient clock

`Claims::{expires, issued, not_before}`, `Grant::expires`, and `Peer::expires` are
`kio::clock::Wall` instead of `SystemTime`, and `Claims::with_expires` and `with_issued`
take one. Convert with `Wall::try_from(system_time)?`, or read `kio::clock::wall()`.

`Grant::deadline` returns a `kio::clock::Instant` instead of a `tokio::time::Instant`.
Wait on it with `kio::clock::sleep_until`, which runs on tokio's clock in production.

The `tokio` Cargo feature is removed: drop it from `features`. `Key::from_file_async` is
removed; call `tokio::fs::read_to_string(path).await?.parse::<Key>()`, or `Key::from_file`
from a blocking task.

`deadline` and `validate` read wall time from `kio::clock::wall()`, so a test on `kio::clock::sim` or a `kio::clock::Manual` clock decides when a grant expires; stamp `expires` from that clock too.

`Key::verify` and the reference server's default expiry use that wall clock too.
Session `End` durations and the server's idle-session accounting use its monotonic clock, so advancing controlled time advances those durations without a host-clock wait.

### Crypto runs on rind ([#7570](https://github.com/moq-dev/moq/pull/7570), [#10684](https://github.com/moq-dev/moq/pull/10684))

Signing, verifying, key generation, and the HTTP clients' TLS run on [rind](https://github.com/kixel-ai/rind), a pure-Rust library, instead of aws-lc-rs, `p256`, and `p384`.
Token, JWK, and key formats are unchanged.

- `Error` no longer implements `From` for `aws_lc_rs::error::{Unspecified, KeyRejected}` or `p256::elliptic_curve::{Error, pkcs8::Error}`: convert those errors in your own code, since moq-auth no longer produces them.
- `Algorithm` no longer converts into `jsonwebtoken::Algorithm`: replace `jsonwebtoken::Algorithm::from(alg)` with your own mapping.
- `Error::Other` is removed.
- `KeyError::MissingEcX` and `KeyError::MissingEcY` are removed, since nothing returned them. Drop any match arms on them.
- A private EC JWK whose `d` does not match its `x` and `y` now fails `Key::sign`, instead of signing tokens its own public key can't verify.
- moq-auth installs rind's jsonwebtoken provider unless the process installed one first, so to use another provider, install it before building a `Key`.
- `Client::new(url, None)` uses rind's TLS with the platform's roots. Pass a `rustls::ClientConfig` to use a different provider.

### Private RSA JWKs are complete ([#6898](https://github.com/moq-dev/moq/pull/6898))

Private RSA JWKs must supply `d`, `p`, `q`, `dp`, `dq`, and `qi`; partial private keys and multi-prime `oth` are refused, including on verify-only imports.
Export a complete two-prime JWK from your key provider or generate one with `moq auth generate --algorithm RS256`.
Existing complete JWKs, public keys, and tokens keep their format; generated RSA keys remain 2048 bits.
`Error` no longer implements `From<rsa::Error>` or `From<rsa::pkcs1::Error>`: handle those dependency errors in your own caller instead of converting them through moq-auth.
`RsaAdditionalPrime` and `RsaPrivateKey::oth` are removed; drop `oth: None` from struct
literals.

### Lease async wrappers are opt-in

The lease's `changed`, `closed`, and `revalidate_requested` methods need the `async` Cargo
feature, which `client` (a default) and `serve` enable. A dependency with `default-features = false` that awaits them adds it:
`moq-auth = { version = "...", default-features = false, features = ["async"] }`. Without it,
drive the `poll_*` methods.
`lease::Producer::poll_revalidate` is `poll_revalidate_requested`, after the wrapper it backs.
The JSON contract and tokens are unchanged.

### Tiers are metric-safe names ([#6778](https://github.com/moq-dev/moq/pull/6778))

A tier is `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`, checked by `tier::validate`; the empty tier is the default.
`Grant::validate` refuses any other with `Error::InvalidTier`, a `Refusal` naming one does not deserialize, and `serve::Server::new` refuses a `Policy::tier` (`moq auth serve --tier`) outside the rule.
Rename tiers that carry spaces, quotes, or other punctuation, for example `gold tier` to `gold-tier`.

### Typed admission refusals ([#5996](https://github.com/moq-dev/moq/pull/5996))

`Error::Refused` now carries a `Refusal`; construct `Error::Refused(Refusal::default())` for an unattributed refusal and match `Error::Refused(refusal)` to read `reason`, `root`, and `tier`.
HTTP auth servers can return that JSON shape with 403; legacy plain-text 401/403 still refuses without attribution.

### `serve::Refusal` is `serve::Denial` ([#6510](https://github.com/moq-dev/moq/pull/6510))

The reference server's policy failure is `serve::Denial`, so `Refusal` names only the shared 403 body, `moq_auth::Refusal`.
Rename `serve::Refusal` to `serve::Denial`; `Policy::decide` and `Server::answer` return
it. `NoAccess` gains `root: Option<String>`, and `TokenLimit` and `RemoteLimit` become
`{ root: Option<String> }`, each the verified token's root. New variants:
`MalformedToken(String)` for a token that is not UTF-8 or whose JWT header does not decode,
and `Expired { root }` for an expired token, both formerly `InvalidToken`; `MalformedChain`;
and `DuplicateJwt`.

### Revalidate cadences under a second are refused ([#9354](https://github.com/moq-dev/moq/pull/9354))

`Grant::validate`, `serve::Server::new`, and `moq auth serve --revalidate` refuse a cadence
below one second, not just zero, with `Error::ShortRevalidate`, which replaces
`Error::ZeroRevalidate`. Raise any sub-second cadence to at least `1s`.

### `Client::connect` has no timeout of its own ([#5765](https://github.com/moq-dev/moq/pull/5765))

`Client::connect` waits on the auth server for as long as its caller does, and dropping the future drops the request.
A caller without its own deadline, such as a handshake deadline, wraps the call in one, for example `tokio::time::timeout(Duration::from_secs(10), client.connect(request))`.
`attach`, revalidate, and end keep their ten-second bound and still report a stalled server as `Error::Unavailable`.

### `Key` and `KeySet` parse through `FromStr` ([#6471](https://github.com/moq-dev/moq/pull/6471))

The inherent `Key::from_str` and `KeySet::from_str` are replaced by `impl FromStr`, with the same `Error`.
Call `text.parse::<Key>()`, or bring `std::str::FromStr` into scope to keep calling `Key::from_str`.

### Gateway transports and key sets are non-exhaustive ([#3943](https://github.com/moq-dev/moq/pull/3943))

`Transport` gains `Rtmp`, `Srt`, `WebRtc`, `WebTransport`, `Tls`, and `Unknown` (any name
this version does not know) and loses `Iroh`; `serve::Keys` gains `Set`. `Transport`,
`serve::Keys`, `Event`, `Role`, and `Algorithm` are `#[non_exhaustive]`, so add a wildcard
arm. A `tls://` session reports `Tls` instead of `Tcp`.
A WebTransport session reports `WebTransport` instead of `Quic`, so a policy keyed on `Quic` must accept both.
A JWT verified with one key must carry that key's `kid`; a token without one is accepted only when the key has none.

```rust
match transport {
	Transport::Quic => {}
	_ => {}
}
```

## 0.1 -> 0.2

### `serve` matches 0.14 relay auth (#4319)

`serve::Policy::revalidate` and `expires` are `Option<Duration>`, defaulting to `None`, so a grant is never re-checked or closed unless you set them.
`serve::Server::new` returns a `Result`: it refuses `revalidate` without `expires` (`Error::UnboundedRevalidate`) and session limits without `revalidate` (`Error::LimitsWithoutRevalidate`).
A session presenting both a JWT and a client certificate is refused with `Refusal::TokenAndCertificate`.
`Key::verify` enforces `nbf` (`Claims::not_before`, failing with `Error::TokenNotYetValid`) and ignores `iss`, `sub`, and `jti`; any other unknown claim still refuses the token.
To keep the old 60 s re-check bounded at 24 h, set `revalidate` and `expires` to those values, and handle the `Result` from `Server::new`.

## moq-token 0.7 -> moq-auth 0.1

### moq-token is moq-auth (#3684)

`Claims` holds `Patterns`, and `Claims::authorize` returns pattern residuals.
A `publish` or `subscribe` grant is a pattern: `alice` covers only `alice`, so sign `alice/**` for the subtree.
Replace `moq_token` with `moq_auth` in your imports.
