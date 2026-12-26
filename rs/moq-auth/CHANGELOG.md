# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.6...moq-auth-v0.22.7) - 2026-12-26

### Added

- *(kixel-net,moq-net,moq-relay)* push tracks to one listener over kixel links ([#14095](https://github.com/moq-dev/moq/pull/14095))
- *(kixel-net,moq-auth)* add push and listen prefix grants ([#14067](https://github.com/moq-dev/moq/pull/14067))
- *(relay)* serve every HTTP listener with progress deadlines ([#13339](https://github.com/moq-dev/moq/pull/13339))
- *(auth)* let an auth server attach metadata to a connection ([#13270](https://github.com/moq-dev/moq/pull/13270))
- *(auth)* grant 1:1 tunnel dial and accept rights ([#12842](https://github.com/moq-dev/moq/pull/12842))

### Fixed

- *(moq-auth)* index auth serve sessions and cap attached tokens ([#14183](https://github.com/moq-dev/moq/pull/14183))
- *(auth)* bound token and prefix bytes in Rust and JS ([#14185](https://github.com/moq-dev/moq/pull/14185))
- *(crypto)* end an unrooted certificate chain with its leaf ([#13677](https://github.com/moq-dev/moq/pull/13677))
- *(tokio,auth,relay)* bound the fingerprint fetch and pin localhost ([#13315](https://github.com/moq-dev/moq/pull/13315))
- *(auth)* treat a 401 with a Basic challenge as unavailable ([#13300](https://github.com/moq-dev/moq/pull/13300))
- *(auth)* bound the prefix count in a grant ([#13288](https://github.com/moq-dev/moq/pull/13288))
- *(auth)* judge a client certificate chain once, at the handshake ([#13205](https://github.com/moq-dev/moq/pull/13205))
- *(auth)* log why a session was refused, and warn on a wrong auth-server secret ([#12993](https://github.com/moq-dev/moq/pull/12993))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- *(deps)* drop wiremock, tower-http 0.7, and the direct chrono dev-dependency ([#14013](https://github.com/moq-dev/moq/pull/14013))
- Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats ([#13501](https://github.com/moq-dev/moq/pull/13501))
- *(quest)* re-split legacy m4 into versioned milestones ([#13338](https://github.com/moq-dev/moq/pull/13338))
- *(auth)* share a path-parts parity fixture and document strip_prefix ([#13258](https://github.com/moq-dev/moq/pull/13258))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))

### Added

- `moq_auth::path::normalize` and `path.normalize` in `@moq/auth` let hosts rewrite grant roots with the same slash and escape rules as the auth packages.
- `serve::Keys::Loaded` verifies against a key set the embedding process parsed itself, so a relay that also verifies tokens outside the reference policy can check them against the same keys by sharing the same `Arc<KeySet>`; a rotation reaches another verifier only if the embedder hands it the new set too. The set refuses a repeated `kid` as a parsed one does.
- Auth requests carry `identity`, the peer a transport outside X.509 verified (a public key its handshake proved), and `Transport::Embedded` names a transport the application embedding the relay accepts sessions on itself. Both are set only by such an embedder, never by the relay's own listeners or the client. `@moq/auth` parses `identity` and, until its next API-breaking release, reads `embedded` as `unknown`. A 0.22.0 server reads `embedded` as `unknown` and ignores `identity`; an older one refuses `embedded`.
- `lease::Reason::Reconnect` (`reconnect` on the wire) lets a decider ask a session to move to a fresh one, such as when a bound on its lifetime is reached or its credential must be presented again, rather than end it outright.

### Changed

- A 401 with a `WWW-Authenticate: Basic` challenge rejects the relay's own secret, so `Client` reports `Unavailable` and live leases last until `expires`. `serve::Server` sends that challenge for a missing or wrong secret. A 401 without it still refuses.
- `Client` ignores `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY`: requests carry a credential, so they go straight to the configured auth URL rather than through a proxy that could read or answer them.

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.5...moq-auth-v0.22.6) - 2026-12-24

### Other

- updated the following local packages: moq-net

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.4...moq-auth-v0.22.5) - 2026-12-24

### Fixed

- *(auth)* judge a client certificate chain once, at the handshake (backport #13205)

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.3...moq-auth-v0.22.4) - 2026-12-20

### Added

- `moq_auth::path::normalize` and `path.normalize` in `@moq/auth` let hosts rewrite grant roots with the same slash and escape rules as the auth packages.
- `serve::Keys::Loaded` verifies against a key set the embedding process parsed itself, so a relay that also verifies tokens outside the reference policy can check them against the same keys by sharing the same `Arc<KeySet>`; a rotation reaches another verifier only if the embedder hands it the new set too. The set refuses a repeated `kid` as a parsed one does.
- Auth requests carry `identity`, the peer a transport outside X.509 verified (a public key its handshake proved), and `Transport::Embedded` names a transport the application embedding the relay accepts sessions on itself. Both are set only by such an embedder, never by the relay's own listeners or the client. `@moq/auth` parses `identity` and, until its next API-breaking release, reads `embedded` as `unknown`. A 0.22.0 server reads `embedded` as `unknown` and ignores `identity`; an older one refuses `embedded`.
- `lease::Reason::Reconnect` (`reconnect` on the wire) lets a decider ask a session to move to a fresh one, such as when a bound on its lifetime is reached or its credential must be presented again, rather than end it outright.

### Changed

- `Client` ignores `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY`: requests carry a credential, so they go straight to the configured auth URL rather than through a proxy that could read or answer them.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.2...moq-auth-v0.22.3) - 2026-12-13

### Other

- updated the following local packages: moq-net

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.1...moq-auth-v0.22.2) - 2026-12-11

### Other

- updated the following local packages: moq-net

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-auth-v0.22.0...moq-auth-v0.22.1) - 2026-12-08

### Other

- head the shipped 0.22.0 changelog entries under their versions

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-auth-v0.2.4...moq-auth-v0.22.0) - 2026-12-06

### Added

- Auth requests carry `host`, the host the client dialed: the `Host` header on HTTP and WebSocket, where `server_name` stays the TLS SNI only. A server that scopes tenants by hostname can now scope plaintext sessions.
- Token claims and grants carry optional bitrate caps again: each role is an `Access` of its patterns and an optional `Rate` (bits per second), the shape of the wire. A capped role is written as `{"path": [...], "rate": bps}`, which released verifiers refuse rather than drop the cap; key scopes still refuse it.
- Auth requests carry `relay`, the relay software's `name/version` token, so a server can tell which grant fields a relay reads.

### Changed

- [**breaking**] Removed the unvalidated public `Key::decode`.
- [**breaking**] A grant with a field this reader does not know is refused, as an unknown claim is, and a 2xx the client cannot read is `Error::InvalidGrant`, final rather than an outage. A grant's `link` (`Link::Peer` or `Link::Upstream`) replaces `peer` and `upstream`; `peer: true` is still read and written beside it for relays before 0.22. `serve::Link` moved to `Link`, `serve::Rule` holds an `Access` per role, and `Event` and `Role` are `#[non_exhaustive]`.

- Auth requests distinguish `webtransport` from native `quic`. Upgrade auth servers before relays: older servers reject the new value. Rust and JavaScript auth parsers now map future transport names to `unknown`.
- `moq auth serve` refuses a query carrying more than one `jwt`, even an empty or escaped one, with `serve::Refusal::DuplicateJwt` instead of believing the last. The value is percent-decoded once.
- `Client::connect` no longer times out on its own: the caller's deadline bounds it, and dropping the future drops the request. `attach`, revalidate, and end keep a ten-second bound, reported as `Error::Unavailable`.

## [0.2.4](https://github.com/moq-dev/moq/compare/moq-auth-v0.2.3...moq-auth-v0.2.4) - 2026-11-03

### Other

- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release
- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release

## [0.2.3](https://github.com/moq-dev/moq/compare/moq-auth-v0.2.2...moq-auth-v0.2.3) - 2026-11-03

### Fixed

- *(auth)* backport dot-segment and redirect refusals

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-auth-v0.2.1...moq-auth-v0.2.2) - 2026-10-22

### Other

- updated the following local packages: kio, moq-pattern

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-auth-v0.2.0...moq-auth-v0.2.1) - 2026-10-03

### Fixed

- *(auth,hang)* out-of-range auth durations and catalog walls no longer panic ([#4600](https://github.com/moq-dev/moq/pull/4600))

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.5...moq-auth-v0.2.0) - 2026-09-30

### Added

- *(net)* read a subtree through an origin mount ([#4271](https://github.com/moq-dev/moq/pull/4271))

### Fixed

- *(hls,auth)* redact credentials from URLs in errors ([#4536](https://github.com/moq-dev/moq/pull/4536))
- *(auth)* make grant expiry exact, dropping the clock-skew grace ([#4368](https://github.com/moq-dev/moq/pull/4368))
- *(auth)* admit a SETUP token equal to the jwt query ([#4359](https://github.com/moq-dev/moq/pull/4359))
- *(auth)* [**breaking**] restore 0.14 auth parity ([#4319](https://github.com/moq-dev/moq/pull/4319))

### Other

- *(auth)* run the outage tests on a paused clock without sockets ([#4527](https://github.com/moq-dev/moq/pull/4527))

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.4...moq-auth-v0.1.5) - 2026-09-27

### Added

- *(net)* the SETUP AUTHORIZATION TOKEN option reaches the verifier ([#4278](https://github.com/moq-dev/moq/pull/4278))

### Fixed

- *(auth)* root public and mTLS rules at / ([#4318](https://github.com/moq-dev/moq/pull/4318))

### Other

- *(auth)* run the outage grant test on the real clock ([#4291](https://github.com/moq-dev/moq/pull/4291))

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.3...moq-auth-v0.1.4) - 2026-09-26

### Fixed

- *(auth)* keep accepted grants on fixed expiry deadlines ([#4237](https://github.com/moq-dev/moq/pull/4237))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.2...moq-auth-v0.1.3) - 2026-09-26

### Other

- *(auth)* wait on the recorded request instead of a fixed sleep ([#4194](https://github.com/moq-dev/moq/pull/4194))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.1...moq-auth-v0.1.2) - 2026-09-25

### Fixed

- *(auth)* read and write legacy put/get token grants ([#4190](https://github.com/moq-dev/moq/pull/4190))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-auth-v0.1.0...moq-auth-v0.1.1) - 2026-09-25

### Added

- *(net)* an announce says whether its route entered here or from a peer ([#3972](https://github.com/moq-dev/moq/pull/3972))

## [0.1.0](https://github.com/moq-dev/moq/releases/tag/moq-auth-v0.1.0) - 2026-09-23

### Added

- *(relay)* push a re-check to live sessions ([#3778](https://github.com/moq-dev/moq/pull/3778))
- *(auth)* [**breaking**] one type per contract concept ([#3776](https://github.com/moq-dev/moq/pull/3776))
- *(auth)* [**breaking**] the lease reports what it ended with, and the relay Lease owns the recheck ([#3739](https://github.com/moq-dev/moq/pull/3739))
- *(relay)* let the embedder admit sessions in process ([#3735](https://github.com/moq-dev/moq/pull/3735))
- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))
- *(relay)* admit every session through a moq-auth lease ([#3688](https://github.com/moq-dev/moq/pull/3688))
- *(auth)* moq auth serve is the reference auth server ([#3686](https://github.com/moq-dev/moq/pull/3686))
- *(auth)* moq-auth and @moq/auth own the contract and the token ([#3684](https://github.com/moq-dev/moq/pull/3684))

### Fixed

- *(auth)* end a session when a re-check no longer grants ([#3774](https://github.com/moq-dev/moq/pull/3774))

### Added

- `Request`, `Grant`, and `Event`: the JSON contract between a relay and an auth server.
- `lease::{Producer, Consumer}`: the handle a session holds for the grant that admitted it.
- `Client`: the HTTP implementation, driving a lease against `--auth-url`.
- `lease::Consumer::revalidate` asks the producer to re-check now; `Producer::{poll_revalidate, revalidate_requested}` resolve once per burst. A fixed lease is a no-op. The HTTP client POSTs at once when idle or in backoff, and once more when a nudge arrives during an in-flight re-check.
- `lease::Reason::Invalid`: a re-check whose grant fails validation (`end.reason` is `invalid`).

### Fixed

- A re-check that answers 401 or a 2xx that fails `Grant::validate` ends the session instead of retrying until `expires`.
- `Grant::validate` and the lease expiry deadline tolerate a few seconds of clock skew.

### Breaking

- `Counters` is gone. `Client::connect` takes only the request; `lease::Consumer::close(reason, bytes)` reports the totals, and `Drop` reports zero. `Producer::closed` returns `(Reason, Bytes)`.
- `Request::new(node, transport, path)` mints the session id; the four-argument form and `Request::connect` are gone.
- An `oct` JWK without `kty` is refused rather than defaulted.
- `serve::Rules` is gone; `Policy.public` and `Policy.mtls` are `Permissions`.
- `serve::Policy::decide` authorizes a token at the dialed path with `Claims::authorize` and grants the residuals, instead of refusing when `root != path`.

### Changed

- Renamed from `moq-token`. `Claims` and `Scope` carry `moq-pattern` unions under `publish` and `subscribe`; the prefix-shaped `put` and `get` fields are refused.
- `Claims::authorize` returns pattern residuals instead of prefixes.
