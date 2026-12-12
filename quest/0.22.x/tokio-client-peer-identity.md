# [S] Expose server peer_identity() on moq_tokio::Connection

## Goal

`moq_tokio::Connection::peer_identity(&self) -> Option<tls::PeerIdentity>` exposes the dialed server's validated certificate chain across all TLS client transports (QUIC, WebTransport, `tls://`, and `wss://`), retaining custom trust roots on `Connect` for `lineage()` (empty roots for OS-verified chains) and returning `None` whenever the dial did not authenticate the server against configured/OS trust roots (including `tls.insecure = true`, plaintext `http://` WebTransport certificate-pin bootstrap, and plaintext transports).

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ cover all TLS client transports (QUIC, WebTransport, `tls://`, and `wss://` via a small `qmux::ws` accessor), retain custom trust roots on `moq_crypto::tls::Connect` for `PeerIdentity::lineage()` (leaving roots empty for `rustls-platform-verifier` OS chains), and return `None` when verification is unauthenticated (including `tls.insecure = true` and plaintext `http://` fingerprint bootstrap) so callers never treat an unauthenticated chain as a verified peer identity (rejected: QUIC/`tls://` only with unverified chains exposed; declining `peer_identity()` in favor of custom verifiers).

- `rs/moq-crypto/src/tls/mod.rs`: add a `Connect`-side helper/constructor building `PeerIdentity` from a validated server certificate chain plus `Connect`'s custom roots (returning `None` when `insecure` is set), keeping `PeerIdentity` fields private and `Serve::peer` unchanged.
- `rs/qmux/src/ws.rs`: expose `peer_certificates(&self) -> Option<&[CertificateDer<'static>]>` on TLS WebSocket sessions (mirroring `qmux::tls::Session::peer_certificates`).
- `rs/moq-tokio`:
  - Base `peer_identity` eligibility on the actual verification mode used for each dial, not only `Connect.insecure`: in `quic/backend.rs`, an `http://` WebTransport dial fetches `/certificate.sha256` over plaintext HTTP and replaces the verifier with that unauthenticated pin even when `Connect.insecure == false`, so return `None` whenever plaintext `http://` bootstrap supplied the pin.
  - Capture peer certificates during authenticated QUIC/WebTransport (`quic/backend.rs` via `quic::driver::Connection::peer_identity`), `tls://` (`tcp.rs`), and `wss://` (`websocket.rs`).
  - Plumb `Option<tls::PeerIdentity>` through `client::Dialed` into `Connection`'s live and draining state (`connection.rs`) and expose `Connection::peer_identity(&self) -> Option<tls::PeerIdentity>` (updating across reconnects/migrations).
- Add tests covering private-CA leaf SHA-256 fingerprint and `lineage()` inspection on QUIC, `tls://`, and `wss://`, plus `None` on `tls.insecure = true`, plaintext `http://` WebTransport bootstrap, and plaintext (`tcp://`, `ws://`).

Public API: additive (`moq_tokio::Connection::peer_identity`, `moq_crypto::tls` `Connect` peer-identity constructor, `qmux::ws` `peer_certificates`). Wire: none.

## Closes

- [#11386](https://github.com/moq-dev/moq/issues/11386)
