# [M] Native transports run on the process's rustls crypto provider

## Goal

An application embedding `moq-tokio` or `moq-uring` can choose the backend for
the native transports' cryptography (ring, aws-lc-rs in FIPS mode, OpenSSL,
SymCrypt, or any other rustls `CryptoProvider`) by installing it as rustls'
process default. The TLS handshake, QUIC packet and header protection,
address-validation tokens, stateless reset tokens, certificate pinning, and
moq-tokio's forwarding and mDNS proofs all run on that provider. When no
default is installed, they use rind, as they do today. rind still runs the
few operations a rustls provider can't express (see Plan). A downstream user
asked for this because some of their consumers will only accept particular
crypto implementations, and stock ring or aws-lc-rs doesn't always satisfy
them either. That is why this goes through a provider instead of
ring/aws-lc-rs feature flags.

Non-goals: dropping rind from the dependency graph (it still compiles, just
unused except for the Plan's documented exceptions); feature flags; a new config
field; the QUIC Retry integrity tag, which stays on rind (see Plan);
moq-auth, moq-e2ee, moq-webrtc, moq-rtmp, moq-hls, moq-ffi, and the
moq-relay/moq-cli binaries, which stay on rind.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan`):

- ✅ Runtime selection through rustls' process default (rejected: ring and
  aws-lc-rs feature flags, because they cover only those two backends and
  bring back the exclusion gate; a default-on `rind` feature that
  `default-features = false` turns off, deferred until someone needs rind out
  of `Cargo.lock`; dropping the work and pointing users at moq-net's
  transport trait). This revisits the 2026-10-26 "MoQ on rind" decision
  ("one provider and no exclusion gate"): features stay additive and moq
  ships no C crypto, so `sh/rs/crypto.py` stays as is.
- ✅ Scope is the native transport stack: kuic, qmux, moq-tokio, moq-uring
  (rejected: also moq-auth's jsonwebtoken provider).
- ✅ The provider comes from `rustls::crypto::CryptoProvider::get_default()`,
  falling back to rind (rejected: an explicit `crypto` config field, with or
  without the process default as a fallback). Installing a different
  provider after a config is built does not change that config, which is
  rustls' usual init-order rule.
- ✅ The Retry integrity tag stays on rind, permanently (rejected: a
  follow-up asking rustls upstream for a public 16-byte `AeadKey`
  constructor; blocking this quest on that API). Retry uses AES-128-GCM with
  a fixed 16-byte key, and rustls 0.23.46 only lets outside code build
  32-byte `AeadKey`s (`with_length`, `quic::KeyBuilder`, and
  `DirectionalKeys::new` are crate-private). The key and nonce are public
  RFC 9001 constants, so the tag guards against corruption and off-path
  injection, not secrecy. quinn-proto 0.11.19 likewise runs Retry, reset,
  and token crypto on ring or aws-lc-rs directly, whatever provider rustls
  uses. Say this in the `moq_tokio::crypto` rustdoc.

Implementation guidance (agent choices from review):

- Where a rustls config exists, it is the single source of the provider.
  kuic already takes its provider from the rustls config it is given
  (`initial_suite(inner.crypto_provider())` in `crypto/rustls.rs`). It
  derives its token key and everything else per connection from that same
  provider, so a connection never splits across two backends. moq-tokio,
  qmux, and moq-uring read the process default only where they build rustls
  configs themselves. Stateless resets are endpoint-scoped (RFC 9000
  §10.3: an endpoint sends them for connection IDs it doesn't know), so
  kuic's `EndpointConfig` takes one provider for its reset and CID keys.
  moq-tokio and moq-uring pass the provider they resolved. A one-shot
  moq-uring endpoint created for a dial that supplies its own TLS config
  uses that config's provider. A dial on a shared endpoint whose TLS
  config's provider isn't the endpoint's (`Arc::ptr_eq`, which holds for
  configs built from the installed default) fails with an error instead of
  splitting a connection across two backends. Decided 2026-11-30
  (maintainer, review): ✅ keep the check and add a public
  `Endpoint::provider()` for callers to build TLS configs from (rejected:
  dropping the check, which silently splits backends; leaving it to the
  implementer). The PR's Impact section notes the new requirement: a
  config built with its own `Arc` of an identical provider is now refused
  on a shared endpoint.
- `moq_crypto::provider` grows a second accessor. `provider()` becomes "the
  process default, else rind" for the transports. A new `rind()` returns
  rind's provider, and moq-auth's reqwest TLS uses `rind()` so it stays on
  rind per the non-goal. `install_default()` stays for the binaries. Note
  that `moq_tokio::crypto::provider` and `moq_crypto::provider::provider`
  change meaning under the PR's Impact section.
- Move these direct rind calls onto the provider's primitives, taking the
  suites from the provider's cipher suites:
  - address-validation token sealing (`crypto/rind.rs`'s
    `HandshakeTokenKey`): AES-256-GCM through the TLS13_AES_256_GCM_SHA384
    suite's `quic::Algorithm::packet_key`, built from a 32-byte `AeadKey`
    with a zero IV and packet number 0. Every token gets its own key from a
    random HKDF salt, so the fixed nonce stays safe. This keeps today's token
    format, so mixed relay versions only cost an extra Retry.
  - HKDF and HMAC in kuic (`crypto/rind.rs`, `token.rs`,
    `config/endpoint.rs` for the reset and CID keys, `config/server/mod.rs`):
    use the TLS13_AES_128_GCM_SHA256 suite's `tls13::Hkdf`
    (`extract_from_secret`, `expander_for_okm`, `hmac_sign` with
    `OkmBlock::new`). Every existing derivation is HKDF-SHA256 or
    HMAC-SHA256, so the reset tokens and CID keys derived from an unchanged
    reset secret stay the same across a rolling restart. Use the AES-256
    suite only for token sealing.
  - moq-tokio: `crypto::sha256` for certificate fingerprints (`tls.rs`'s
    `FingerprintVerifier`) through the suite's `hash_provider`, keeping the
    SHA-256 fingerprint format. The forwarding HMAC
    (`quic/driver/forward.rs`) and the mDNS proof HMAC (`mdns.rs`) go
    through the same SHA-256 `hmac_sign`. `OkmBlock` holds at most 64 bytes,
    so hash a longer key first, as RFC 2104 does.
  - secret key material that kuic draws from `rand` (`config/endpoint.rs`,
    `config/server/mod.rs`): draw it from the provider's `secure_random`,
    routed through kuic's `entropy` module so seeded tests still replay.
    Values that aren't secret, such as connection IDs, stay on `rand`.
- Constant-time comparison (`rind::constant_time::verify` in moq-tokio)
  isn't a provider primitive, so it stays on rind. So do self-signed key
  generation (`rind-rcgen` and the `rind::rand` certificate serial, since
  the generated key is loaded back through the provider's `key_provider`)
  and the `moq_crypto::cpu::Dit` guard, which does nothing for another
  provider's calls. Document all three in the `moq_tokio::crypto` rustdoc.
- A provider missing a QUIC-capable TLS13_AES_128_GCM_SHA256 suite (Initial
  packets and SHA-256) keeps kuic's existing contract: each connection fails
  with an error naming the missing suite (`initial_suite`'s `None`), and
  kuic's constructors stay infallible. Only a QUIC server seals or opens
  address-validation tokens, so only it needs TLS13_AES_256_GCM_SHA384;
  clients just echo tokens as opaque bytes. moq-tokio and moq-uring check
  the suites each role needs when building a QUIC server or a QUIC client
  config, which can already fail, and fail early there. A WebSocket-only
  caller isn't checked for QUIC suites.
- Verify it a second way with an integration-test binary. It installs a
  wrapping provider as the process default; the wrapper delegates to rind
  and counts calls per primitive. Drive a handshake, a stateless reset, an
  address-validation token, certificate pinning, and forwarding through
  moq-tokio (QUIC and WebSocket), plus one handshake through moq-uring on
  Linux, and assert that every primitive went through the wrapper. Add no
  ring or aws-lc-rs dev-dependency, so the test builds compile no C crypto
  either.
- Update the rind-only crate docs (`moq-crypto`'s description, the
  `moq_tokio` and `moq_tokio::crypto` module docs) in the same PR. For
  `doc/`, leave a stub (a heading plus bullet notes on installing another
  provider) for the maintainer to write.
- The PR adds a follow-up quest with a `Maintainer (action):` item to answer
  the downstream request and promote the change.

## Related

- [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) - multipath
  touches `moq-crypto` and kuic's crypto module; rebase onto whichever lands
  first
