# Migrating @moq/auth

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Impact

`Key` and `KeySet` are removed in favor of directional APIs. Parse or inspect a JSON key with `Jwk.parse` and import it with `Jwk.intoSigning` or `Jwk.intoVerifying`. Use `SigningKey.generate`, `SigningKey.sign`, and `SigningKey.verifying` for issuers. Use `VerifyingKey.verify` and `VerifyingSet` for verifiers. Verification keys contain no asymmetric private fields, and a `VerifyingSet` has no signing operation.

The old static `Key` and `KeySet` facades, their schemas, and operation-mutation helpers are gone. A verifier set accepts only imported `VerifyingKey` instances, so passing a signer requires an explicit `await signer.verifying()`. A JWKS must contain verification-capable entries. Remove sign-only entries before loading it as a `VerifyingSet`.

Rust users make the corresponding migration from `Key` and `KeySet` to `Jwk`, `SigningKey`, `VerifyingKey`, and `VerifyingSet`. Rust `Request::detail` is now `Event::End.detail`, while the serialized HTTP JSON remains unchanged. Auth servers validate configured key files, sets, and key directories during construction and return a path-bearing key configuration error for malformed input.

### Tokens, key scopes, and grants write bare prefixes

Upgrade readers to at least 0.22 before deploying 0.23 writers. Earlier readers take
bare prefixes as exact paths. `Key.sign`, `Key.public`, `ScopeSchema`, and `GrantSchema`
now write `alice` for its subtree and `""` for everything under the root. A typed
`Grant` or key with bare prefixes can be serialized directly.

0.22 and 0.23 read both spellings. Existing tokens and keys still work. Before 0.24,
replace `alice/**` with `alice` and `**` with `""` in key scopes and auth server responses,
and reissue any tokens with those spellings that will still be valid then.

## 0.2 -> 0.22

### Auth roles are prefixes, with an optional bitrate cap

Every role in `Claims`, a key's `Scope`, and a `Grant` is a list of prefixes, each covering
its subtree: `alice` now covers `alice/cam` too, where 0.2.3 read it as one broadcast.
Verification and `GrantSchema` read `alice/**` and `**` as `alice` and `""` and refuse every
other wildcard; `Key.sign` refuses a member holding `*`. Parsed output writes each prefix as
`foo/**` or `**`, so answer a relay with `GrantSchema.parse` output rather than a raw object.

A `Claims` or `Grant` role is an `Access`: a prefix list, or `{ path, rate }` with a cap in
bits per second, which moq-auth 0.2.x refuses. A `Grant`'s `publish` is a `Publish`
(`PublishSchema`), whose object form may also name `exclude_hidden` prefixes beneath which the
session publishes no hidden path. `Claims.authorize` returns `Prefixes` in each role.

The package re-exports `InvalidPrefix`, `Prefix`, and `Prefixes` from `@moq/net/prefix`
instead of `@moq/pattern`'s `InvalidPattern`, `Pattern`, `Patterns`, `Segment`,
`Specificity`, and `compareSpecificity`. `PatternListSchema` is `PrefixListSchema`, and
`patterns(texts)` is removed: call `Prefixes.parse(texts)`.

`Key.decode` is removed. Use `Key.verify(key, token)` for MoQ tokens so signature, algorithm, key ID, strict claims, key scope, expiry, and not-before are all checked.
Use a JWT library directly for a different application's payload and validation policy.

### Claims use the documented field names ([#9001](https://github.com/moq-dev/moq/pull/9001), [#8368](https://github.com/moq-dev/moq/pull/8368))

- `Claims` fields `exp`, `iat`, and `nbf` are `expires`, `issued`, and `notBefore`, and a
  `jti` is read as `id`. `ClaimsSchema` still parses a raw payload's `exp`/`iat`/`nbf`/`jti`
  into the new names, and `Key.sign` throws on the old names.
- `Key.sign` takes `ClaimsInput`, a `Claims` whose `root` is optional, and refuses `put` and
  `get`; pass `publish` and `subscribe`.
- `authorize(claims, path)` is `Claims.authorize(claims, path)`, and `scopeAllows(scope,
  claims)` is `Scope.allows(scope, claims)`.

### Grants and requests follow the 0.22 contract ([#8933](https://github.com/moq-dev/moq/pull/8933), [#4816](https://github.com/moq-dev/moq/pull/4816), [#7535](https://github.com/moq-dev/moq/pull/7535), [#7211](https://github.com/moq-dev/moq/pull/7211), [#8923](https://github.com/moq-dev/moq/pull/8923), [#9919](https://github.com/moq-dev/moq/pull/9919))

- `GrantSchema` refuses a field it does not know, and is a pipe, so `GrantSchema.shape` is
  gone; parse with `GrantSchema.parse`.
- A grant marks a cluster link with `link: "peer"` or `link: "upstream"`. `GrantSchema` output
  pairs it with `peer: true`, which a relay before 0.22 reads in its place (as a plain peer,
  even for an upstream: refuse a request with no `relay` where that matters), and reads
  `peer: true` alone as `link: "peer"`.
- `RequestSchema` adds the `attach` event, whose attached token is in `token` and whose id is
  `auth`; `revalidate` and `end` carry `auth` for an attached credential. Narrow on `event`
  before reading `auth`, and handle `attach` in an exhaustive `switch`.

### Times and key sets parse strictly, as `moq-auth` does

`ClaimsSchema` refuses an `exp`, `iat`, or `nbf`, and `GrantSchema` an `expires`, below 0
or above 18446744073. `RequestSchema` refuses a negative `tls.expires` or `duration`.
`KeySet.parse` refuses two keys sharing a `kid`, and `ScopeSchema`
a root `Key.sign` would refuse, such as `/demo`; give each key its own `kid` and spell
scope roots without boundary slashes.

`KeySchema`, `Key.parse`, and `KeySet.parse` refuse a key whose `alg`, `crv`, or EC
coordinate length does not match its `kty`, and a `key_ops` listing `encrypt` or
`decrypt`. `Key.public` and `KeySet.public` throw for a key that cannot verify. A token's
`jti` must be a 1 to 128 character printable-ASCII string. `Key.sign` throws on a root that
`Path.from` would refuse.

### `Key.generate` assigns no `kid`, and the `moq-auth` bin is gone ([#9919](https://github.com/moq-dev/moq/pull/9919), [#8205](https://github.com/moq-dev/moq/pull/8205), [#10695](https://github.com/moq-dev/moq/pull/10695))

- `Key.generate(alg)` no longer assigns a random `kid`. Pass one (`Key.generate(alg, kid)`)
  where a key set selects by `kid`.
- The `moq-auth` bin and its `commander` dependency are removed:
  use `moq auth generate`, `sign`, and `verify` from the `moq` CLI. They write base64url keys
  (every reader auto-detects them), sign an `exp` an hour out by default, and take prefixes
  without wildcards: write `foo/**` as `foo` and `**` as `""`. `moq auth verify` checks no
  connection path: call `Claims.authorize(await Key.verify(key, token), path)` for that.

The package depends on `zod` (`zod/mini`), `@moq/net`, and `@moq/clock` instead of
`@zod/mini`, `@moq/pattern`, and `@hexagon/base64`.

### Multi-prime RSA JWKs are refused ([#6898](https://github.com/moq-dev/moq/pull/6898))

`Key.parse` rejects an RSA JWK containing `oth` instead of discarding it.
Export a complete two-prime JWK or generate a replacement with `Key.generate`; complete private CRT parameters remain required.

### Tiers are metric-safe names ([#6778](https://github.com/moq-dev/moq/pull/6778))

`GrantSchema` refuses a `tier` that is not `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`; the empty tier is the default.
Rename tiers that carry spaces, quotes, or other punctuation, for example `gold tier` to `gold-tier`.

### A token must carry its key's `kid` ([#3943](https://github.com/moq-dev/moq/pull/3943))

`Key.verify` refuses a token whose `kid` header does not match the key's, and a key set accepts a token without a `kid` only when it holds one key that has none.
Sign with the key that will verify it, so the `kid` matches.
`TransportSchema` adds `tls`, which a `tls://` session reports instead of `tcp`, and drops
`iroh`, which now reads as `unknown`.
A WebTransport session reports `webtransport` instead of `quic` (#5293), so a policy keyed on `quic` must accept both.

## @moq/token 0.3 -> @moq/auth 0.2

### @moq/token is @moq/auth

`sign` and `verify` are `Key.sign` and `Key.verify`, and claims are pattern unions: `alice` covers only `alice`, so sign `alice/**` for the subtree.

```ts
import { Key } from "@moq/auth";
const token = await Key.sign(key, { publish: "alice/**" });
```
