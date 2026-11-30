# [M] Native transports run on the process's rustls crypto provider

## Goal

An application embedding `moq-tokio` or `moq-uring` can choose the backend for
every cryptographic operation the native transports perform (ring, aws-lc-rs
in FIPS mode, OpenSSL, SymCrypt, or any other rustls `CryptoProvider`) by
installing it as rustls' process default. kuic, qmux, moq-tokio, and
moq-uring use that provider for the TLS handshake, QUIC packet and header
protection, the Retry integrity tag, stateless reset tokens, and address
validation tokens. When no default is installed, they use rind, as they do
today. A downstream user asked for this because some of their consumers will
only accept particular crypto implementations, and stock ring or aws-lc-rs
doesn't always satisfy them either. That is why this goes through a provider
instead of ring/aws-lc-rs feature flags.

Non-goals: dropping rind from the dependency graph (it still compiles, just
unused when another provider is installed); feature flags; a new config
field; moq-auth, moq-e2ee, moq-webrtc, moq-rtmp, moq-hls, moq-ffi, and the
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

Implementation guidance:

- Read the provider once, where each config is built. Today that is
  `moq_crypto::provider::provider()` and its callers in kuic's client and
  server config, `moq-tokio`'s `tls`/`websocket`, qmux's TLS, and moq-uring's
  endpoint. `moq_crypto::provider` becomes "the process default, else rind";
  its `install_default()` stays for the binaries, which also feed reqwest.
- Remove kuic's direct `rind` calls in non-test code by building them on
  the provider's primitives:
  - the Retry integrity tag in `crypto/rustls.rs`: AES-128-GCM with a fixed
    key and nonce. Use the TLS13_AES_128_GCM suite's `quic::Algorithm`
    packet key, with the IV set to the nonce and packet number 0.
  - the stateless reset HMAC and the HKDF token keys in `crypto/rind.rs`,
    `config/endpoint.rs`, `config/server/mod.rs`, and `token.rs`: use the
    suite's `tls13::Hkdf` (`hmac_sign`, extract/expand).
  - the HKDF that derives the CID key in `config/endpoint.rs`: use the same
    `tls13::Hkdf`.
  - key material that `config/endpoint.rs` and `config/server/mod.rs` draw
    from `rand`: use the provider's `secure_random`. Values that aren't
    secret, such as connection IDs, can stay on `rand`.
- If the provider lacks a QUIC-capable TLS13_AES_128_GCM_SHA256 suite (QUIC
  v1 Initial packets and Retry need it), building the config fails with an
  error that names the missing suite. Don't fall back to another provider
  at runtime.
- Keep rind for things the rustls provider API doesn't cover: self-signed
  key generation (`rind-rcgen`, which already loads the key back through the
  provider's `key_provider`) and the `moq_crypto::cpu::Dit` guard. The guard
  does nothing for another provider's calls. Document both in the
  `moq_tokio::crypto` rustdoc.
- Verify it a second way with an integration-test binary. It installs a
  wrapping provider as the process default; the wrapper delegates to rind
  and counts calls per primitive. Drive a handshake, a Retry, a stateless
  reset, and a resumption token through kuic and moq-tokio (QUIC and
  WebSocket), and assert that every primitive went through the wrapper. Add
  no ring or aws-lc-rs dev-dependency, so the test builds compile no C
  crypto either.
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
