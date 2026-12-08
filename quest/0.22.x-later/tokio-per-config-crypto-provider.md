# [M] Per-listener and per-client CryptoProvider in moq-tokio and moq-relay

## Goal

Add an optional `provider: Option<moq_tokio::crypto::Provider>` field (`#[usage(skip)] #[serde(skip)]`) on `moq_tokio::tls::Listen` and `moq_tokio::tls::Connect` (defaulting to `moq_crypto::provider()`), wired through every TLS builder, client `Bind::endpoint`, `PeerIdentity`, and `moq-relay`'s listeners and cluster dial configs, so an embedder can enforce distinct cipher suites or key exchanges (such as hybrid post-quantum `X25519MLKEM768`) per listener or dialer without changing the process-wide default.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11160](https://github.com/moq-dev/moq/issues/11160). Placed in `0.22.x-later` as a Wave 2 patch-safe additive embedder API.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11160](https://github.com/moq-dev/moq/issues/11160)):
- ✅ Put `#[usage(skip)] #[serde(skip)] pub provider: Option<crate::crypto::Provider>` on `tls::Listen` and `tls::Connect` (already nested inside `listen::Config`, `connect::Config`, `cluster::listen::Config`, `web.rs`, and `uring.rs`, per `AGENTS.md` nesting rules) (rejected: placing `provider` at the top level of `listen::Config`, `connect::Config`, and cluster configs, which duplicates fields and leaves standalone `tls::Listen`/`tls::Connect` callers uncovered).

Verified state on `main`:
- `rs/kuic/src/config/endpoint.rs:24-27, 137-144` already has `pub provider: Option<Arc<rustls::crypto::CryptoProvider>>` and requires the endpoint's provider to `Arc::ptr_eq` the connection's `ClientConfig`/`ServerConfig` provider.
- `rs/moq-tokio/src/crypto.rs:26` already exports `pub use moq_crypto::provider::Provider`.
- Every TLS builder in `rs/moq-tokio/src/tls.rs` hardcodes `crypto::provider()` (`:325` `Identity::generate`, `:1010` `Connect::build`, `:1365` `Listen::load`, `:1525` `Listen::server_config`, `:1616` `Serve::resolver`, `:1711` `PeerIdentity::fingerprint`, `:1759` `PeerIdentity::lineage`, `:1879` `Certificates::from_pem`).
- Client `Bind::endpoint` (`rs/moq-tokio/src/quic/backend.rs:317`) constructs `driver::endpoint::Config::default()` without setting `provider` (server already derives it from `tls.crypto_provider()` at `backend.rs:688`).
- `listen::Config`, `listen::Resolved`, `connect::Config`, `connect::Resolved`, `tls::Listen`, `tls::Connect`, and `cluster::listen::Config` are all `#[non_exhaustive]`.
- Note: open PR [moq-dev/moq#10667](https://github.com/moq-dev/moq/pull/10667) also edits `rs/moq-tokio/src/{listen.rs,tls.rs}` and `rs/moq-relay/src/{config.rs,relay.rs,uring.rs,web.rs}`; rebase/merge cleanly if it lands first.

Implementation guidance:
- Add `#[usage(skip)] #[serde(skip)] pub provider: Option<crate::crypto::Provider>` to `tls::Listen` (`rs/moq-tokio/src/tls.rs:1225`) and `tls::Connect` (`tls.rs:421`), resolving `provider.clone().unwrap_or_else(crate::crypto::provider)` everywhere TLS configs, cert resolvers, and self-signed identities are constructed.
- Retain `Provider` on `PeerIdentity` (and `Certificates` / `Serve` where needed) so `PeerIdentity::fingerprint()` and `PeerIdentity::lineage()` use the listener/client's provider rather than falling back to the global default.
- Pass the resolved `Provider` into `driver::endpoint::Config.provider` in client `Bind::endpoint` (`rs/moq-tokio/src/quic/backend.rs:317`) so `kuic`'s `Arc::ptr_eq` invariant holds for custom client providers.
- Verify `moq-relay`'s cluster listener (`rs/moq-relay/src/cluster/listen.rs:107-112`), cluster dial config (`connect::Config`), HTTPS web listener (`rs/moq-relay/src/web.rs:620`), and `io_uring` listener (`rs/moq-relay/src/uring.rs:145-155`) all propagate `tls.provider` automatically without dropping it during config resolution.
- Add integration tests proving two listeners in the same process can enforce disjoint key-exchange/cipher providers (e.g. one restricted to a custom provider and one on the default) and a client with a matching vs mismatched custom provider succeeds vs fails handshake cleanly.
- Run `just api-diff --deny` to confirm additive-only compatibility.

Public API: additive `provider: Option<crypto::Provider>` on `moq_tokio::tls::Listen` and `moq_tokio::tls::Connect` (Rust-only). Wire: none.

## Closes

- [#11160](https://github.com/moq-dev/moq/issues/11160)
