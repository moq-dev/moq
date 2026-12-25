# [L] Add built-in TLS-ALPN-01 ACME certificate provisioning to standalone moq-relay

## Goal

A single standalone `moq-relay` binary configured with a relay-owned `[acme]` section (`--acme-*` flags) can automatically obtain, persist, and renew Let's Encrypt (or any RFC 8555 ACME CA) certificates over TLS-ALPN-01 on port 443 for both QUIC/WebTransport (UDP 443) and HTTPS/WebSocket (TCP 443), with zero reverse proxy, zero Certbot hooks, port 80 unneeded, zero changes to shared `moq_crypto::tls::Listen`, and zero new crypto dependencies outside `rind`.

Non-goals: DNS-01 / wildcard certificates, multi-node cluster certificate sharing (`moq.pro` keeps external DNS-01 + file reload), HTTP-01 on port 80, exposing ACME flags on `moq --listen` / RTMPS / HLS via `moq_crypto::tls::Listen`, or breaking `moq_relay::Config`'s programmatic `resolver`/`acme_tls_alpn01` embedder hooks in `0.22.x` (moving programmatic hooks onto a builder stays owned by [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md)).

## Plan

Decided 2026-12-25 (maintainer, self-hosting brainstorm & `/quest-plan`): ✅ build an opt-in pure-Rust RFC 8555 + RFC 8737 (TLS-ALPN-01) ACME client in `moq-relay` behind an `acme` Cargo feature (enabled by default for the `moq-relay` binary, opt-in for minimal embedders) using already-linked `reqwest`, `rind`, and `rcgen` with zero new crypto crates (rejected: adding `instant-acme` / spiking it first; dropping built-in ACME for a Certbot/Caddy-only recipe).

Architecture & steps:

1. **Relay-owned additive config surface (`rs/moq-relay/src/config.rs`)**:
   - Add a top-level serializable `[acme]` section on `moq_relay::Config` (and matching CLI flags `--acme-*`, gated on the `acme` feature) rather than modifying `moq_crypto::tls::Listen` (which is `deny_unknown_fields` and shared with `moq --listen`, RTMPS, and HLS):
     - `domains: Vec<String>` (required non-empty list of DNS names to provision; reject wildcards and IPs cleanly at config validation).
     - `email: Option<String>` (ACME contact email, `mailto:` normalized).
     - `cache_dir: PathBuf` (persistent store for account key + issued fullchain/key PEMs, e.g. `/var/lib/moq-relay/acme`, created with `0700` dir / `0600` key permissions).
     - `directory: Url` (defaults to Let's Encrypt production directory; supports staging or local test ACME servers).
   - Validate config invariants before binding: `[acme]` requires `[web.https]` listening (for TCP 443 `acme-tls/1` handshakes) and refuses combining with an embedder-supplied `resolver` or conflicting manual cert/key pairs unless explicitly serving fallback SNI.
   - During `Config::resolve` / `Relay::load`, wire `[acme]` into `listen.tls.resolver`, `web.https.resolver`, and `web.https.acme_tls_alpn01 = true`.
   - Keep `#[serde(skip)]` `acme_tls_alpn01` / `resolver` programmatic fields intact in `0.22.x` so `moq.pro` stays unbroken until [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md).
2. **Pure-Rust RFC 8555 + RFC 8737 client (`rs/moq-relay/src/acme/`, gated on `acme` feature)**:
   - Implement JWS ES256 signing and account key persistence strictly on `rind` (no `ring` / `aws-lc-rs`), HTTP calls on already-linked `reqwest` (`rustls-no-provider`), and CSR + self-signed `id-pe-acmeIdentifier` (`1.3.6.1.5.5.7.1.31`, critical extension carrying SHA-256 of key authorization) validation certificates on `rcgen` + `rind-rcgen`.
   - Implement a shared `Arc<dyn rustls::server::ResolvesServerCert>` resolver wired into both `listen.tls.resolver` (QUIC) and `web.https.resolver` (HTTPS/WSS), with `web.https.acme_tls_alpn01 = true` enabled automatically so `rs/moq-relay/src/listener/demux.rs:25` routes `acme-tls/1` ClientHellos to the active challenge cert while normal `h2`/`http/1.1` and QUIC handshakes receive the issued leaf chain.
   - Drive issuance, exponential backoff on transient CA failures, and proactive renewal (at ~2/3 cert lifetime or ACME ARI `suggestedWindow` if present) on `kio`'s clock, atomically persisting renewed certs to `cache_dir` and swapping the in-memory `CertifiedKey` with zero downtime.
   - Bound all ACME response sizes, challenge polling iterations, and concurrent orders per `AGENTS.md` resource-bounding rules.
3. **Feature gating & docs**:
   - Gate the module behind an `acme` feature in `rs/moq-relay/Cargo.toml` (enabled in `default` so standalone `moq-relay` binaries, Docker, Homebrew, and deb/rpm ship it; library embedders disabling defaults omit it cleanly).
   - Document single-node `[acme]` setup (including port 443 TCP+UDP requirement and single-node limitation vs multi-node DNS-01) in `doc/setup/prod.md`, `doc/bin/relay/config.md`, and `packaging/moq-relay/relay.toml` comments.
4. **Verification**:
   - Build an in-process mock RFC 8555 ACME directory + TLS-ALPN-01 verifier in `rs/moq-relay/tests/` driven by `kio`'s manual clock covering: cold-start issuance, cache reload on restart (no redundant CA order), TLS-ALPN-01 challenge handshake + `id-pe-acmeIdentifier` OID verification, concurrent QUIC + HTTPS serving with the issued cert, proactive renewal before expiry, and backoff on CA 5xx / bad-nonce retry.
   - Verify `cargo tree -p moq-relay` pulls neither `ring` nor `aws-lc-rs`, and run `just ci` (including `--no-default-features` check for minimal embedders).

Public API: additive (top-level `[acme]` field/flags on `moq_relay::Config` and `acme` Cargo feature in `moq-relay`; no change to `moq-crypto` or `moq-tokio`). Wire: none.

## Related

- [Fix Linux systemd packaging, Let's Encrypt cert access, and non-Nix installer drift](/quest/0.22.0/self-hosting-linux-packaging.md) - static `moq-relay` user and `/var/lib/moq-relay` ownership used by `cache_dir`
- [Fail fast on missing moq-relay auth and let web.https share generated TLS certs](/quest/0.22.0/relay-first-run-auth-and-tls.md) - sibling standalone relay TLS fixes
- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - moves embedder `resolver`/`acme_tls_alpn01` hooks off `Config` in `0.23` while serializable `[acme]` remains on `Config`
