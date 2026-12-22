# [S] Warn on expired TLS certificates and expose cert metrics

## Goal

Log a warning whenever an expired TLS certificate is loaded without refusing to start or serve, and expose each served certificate's expiry timestamp and failed reload count on `/metrics` across the relay's QUIC, HTTPS, and cluster listeners.

Non-goals: refusing startup or rejecting handshakes on an expired certificate; inspecting certificates served dynamically by a custom `Listen::resolver` or `Https::resolver` (which sit outside `ServeCerts`, matching `Certificates::fingerprints`); adding ACME renewal logic or external alerting rules.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12952](https://github.com/moq-dev/moq/issues/12952)):
- ✅ Warn at load when a certificate is expired while still starting and serving it (rejected: refusing to start on an expired certificate, so restarts do not turn an expired certificate into a harder outage).
- ✅ Expose each served certificate's expiry and a failed-reload counter on `/metrics` across QUIC, HTTPS, and cluster listeners (rejected: log-only warnings, because a bad rotation keeps the old certificate with a single warning and lets it later expire unnoticed).

Guidance:

1. **Leaf expiry parsing and load warning (`rs/moq-crypto/src/tls/mod.rs`)**:
   - Reuse the `x509_parser::parse_x509_certificate` logic already in `PeerIdentity::expiry()` (`rs/moq-crypto/src/tls/mod.rs:1949`) and `PeerIdentity::name()` (`rs/moq-crypto/src/tls/mod.rs:1833`) via a shared helper over a leaf `CertificateDer`.
   - Record each leaf's parsed expiry (and label-friendly name/fingerprint) on `Certified` (`rs/moq-crypto/src/tls/mod.rs:284,294`) and in `Certificates::from_pem` (`rs/moq-crypto/src/tls/mod.rs:1989`).
   - In `ServeCerts::load_certs` (`rs/moq-crypto/src/tls/mod.rs:2325`), check each loaded leaf's expiry against `kio::clock::wall()`. When expired, emit `tracing::warn!` with the certificate identity (name/fingerprint and expiry timestamp) and proceed to install it; never fail `load_certs` for expiry.
2. **Reload failure counter and `Certificates` read API (`rs/moq-crypto/src/tls/mod.rs`, `rs/moq-tokio`)**:
   - Attach a shared `AtomicU64` reload-failure counter to `ServeCerts` and `Certificates` (`rs/moq-crypto/src/tls/mod.rs:1973`, re-exported by `moq_tokio::tls::Certificates`; fixed `Certificates::from_pem` handles stay at `0`).
   - Increment it in `Reload::spawn` (`rs/moq-crypto/src/tls/mod.rs:2476` and the resync reload branch at `:2485`) whenever `certs.load_certs(...)` fails, keeping the existing warning and the last valid certificate set.
   - Add additive, `#[non_exhaustive]` read accessors on `Certificates` for the served certificates' expiry metadata (in configuration order, empty for resolver-only or non-TLS listeners) and `reload_failures(&self) -> u64`, leaving `fingerprints(&self)` unchanged.
3. **Wire QUIC, HTTPS, and cluster certificates into `Internal` (`rs/moq-relay/src/web.rs`, `rs/moq-relay/src/relay.rs`, `rs/moq-relay/src/internal.rs`)**:
   - **QUIC**: pass the relay's `certificates` handle (`rs/moq-relay/src/relay.rs:298`, covering shared server, tokio workers, and io_uring workers) when a TLS listener is active (skip when no TLS backend is configured, matching `Internal::with_listeners`'s rule against permanently-zero series for absent listeners).
   - **HTTPS**: `Web` loads its own `moq_tokio::tls::Serve` in `build_https_config` (`rs/moq-relay/src/web.rs:675`) via `build_https_tls`; add an accessor on `Web` (e.g. `https_certificates(&self) -> Option<moq_tokio::tls::Certificates>`) returning `Some(tls.serve.certificates())` after `bind()` when HTTPS is configured.
   - **Cluster**: `peers` (`Option<moq_tokio::Listener>`, `rs/moq-relay/src/relay.rs:266,372`) already exposes `moq_tokio::Listener::certificates()` (`rs/moq-tokio/src/server.rs:850`).
   - Register each active listener's `(listener, Certificates)` pair (`"quic"`, `"https"`, `"cluster"`) on `Internal`, guarding against duplicate listener names like `Internal::with_listeners` (`rs/moq-relay/src/internal.rs:216-234`).
4. **`/metrics` exposition and docs (`rs/moq-relay/src/internal.rs`, `doc/bin/relay/http.md`)**:
   - Export:
     - `moq_relay_tls_certificate_not_after_seconds` (gauge, Unix seconds of each served leaf's `notAfter`), labeled by `listener` and a per-cert disambiguator (e.g. `fingerprint` or `name` + `index` so multi-SNI listeners never emit duplicate label sets, which breaks OpenMetrics parsing).
     - `moq_relay_tls_reload_failures` (counter -> `_total`), labeled by `listener`, present from `0` for every registered listener so rates and alerts work from the first scrape.
   - Document both metrics under `GET /metrics` in `doc/bin/relay/http.md`.
5. **Tests**:
   - `moq-crypto` tests: loading an expired certificate succeeds and logs a warning (verified with log capture); `Certificates` reports its exact `notAfter`; a bad rotation increments `reload_failures()` while retaining the previous certificate's expiry.
   - `moq-relay` tests: `/metrics` reports expiry gauges and reload-failure counters across QUIC, HTTPS, and cluster listeners (including multi-cert SNI without duplicate series), updates `not_after_seconds` after a valid reload, and increments `reload_failures_total` on a broken reload while keeping the old expiry.

Public API: additive methods/types on `moq_crypto::tls::Certificates` (re-exported by `moq_tokio::tls`), `moq_relay::web::Web`, and `moq_relay::internal::Internal` (`0.22.x` patch-safe). Wire: none.

## Closes

- [#12952](https://github.com/moq-dev/moq/issues/12952)

## Related

- [Add /ready endpoint for relay drain state](/quest/0.22.x/relay-ready-endpoint.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
- [Expose per-session stats in /sessions and build_info in /metrics](/quest/0.22.x/relay-session-stats-build-info.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
