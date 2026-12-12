# [M] Per-listener and per-client CryptoProvider in moq-tokio and moq-relay

## Goal

Add an optional `provider: Option<moq_tokio::crypto::Provider>` field (`#[usage(skip)] #[serde(skip)]`) on `moq_tokio::tls::Listen`, `moq_tokio::tls::Connect`, and `moq_relay::web::Https` (defaulting to `moq_crypto::provider()`), wired through every TLS builder, client `Bind::endpoint`, `PeerIdentity`, and `moq-relay`'s QUIC, HTTPS/WSS, and cluster listeners/dialers (rejecting mTLS providers that cannot compute SHA-256 peer fingerprints at load time), so an embedder can enforce distinct cipher suites or key exchanges (such as hybrid post-quantum `X25519MLKEM768`) per listener or dialer without changing the process-wide default.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11160](https://github.com/moq-dev/moq/issues/11160). Placed in `0.22.x-later` as a Wave 2 patch-safe additive embedder API.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11160](https://github.com/moq-dev/moq/issues/11160)):
- ✅ Put `#[usage(skip)] #[serde(skip)] pub provider: Option<crate::crypto::Provider>` on `tls::Listen` and `tls::Connect` (already nested inside `listen::Config`, `connect::Config`, `cluster::listen::Config`, and `uring.rs`, plus matching `provider` on `moq_relay::web::Https` under the `web.https` role, per `AGENTS.md` nesting rules) (rejected: placing `provider` at the top level of `listen::Config`, `connect::Config`, and cluster configs, which duplicates fields and leaves standalone `tls::Listen`/`tls::Connect` callers uncovered).

Verified state on `main`:
- `rs/kuic/src/config/endpoint.rs:24-27, 137-144` already has `pub provider: Option<Arc<rustls::crypto::CryptoProvider>>` and requires the endpoint's provider to `Arc::ptr_eq` the connection's `ClientConfig`/`ServerConfig` provider.
- `rs/moq-tokio/src/crypto.rs:26` already exports `pub use moq_crypto::provider::Provider`.
- Every TLS builder in `rs/moq-tokio/src/tls.rs` hardcodes `crypto::provider()` (`:325` `Identity::generate`, `:1010` `Connect::build`, `:1365` `Listen::load`, `:1525` `Listen::server_config`, `:1616` `Serve::resolver`, `:1711` `PeerIdentity::fingerprint`, `:1759` `PeerIdentity::lineage`, `:1879` `Certificates::from_pem`).
- Client `Bind::endpoint` (`rs/moq-tokio/src/quic/backend.rs:317`) constructs `driver::endpoint::Config::default()` without setting `provider` (server already derives it from `tls.crypto_provider()` at `backend.rs:688`).
- `rs/moq-relay/src/web.rs:92, 606-630`: `web::Https` (`#[non_exhaustive]`) holds `cert`, `key`, and `root` directly (not `tls::Listen`), and `build_https_config` constructs a fresh `moq_tokio::tls::Listen::default()`, so setting `listen.tls.provider` alone would leave HTTPS and WSS on the process default.
- `rs/moq-tokio/src/tls.rs:1709-1712`: `PeerIdentity::fingerprint()` calls `crypto::sha(provider).ok()?.hash(leaf)` and returns `None` if the provider lacks a TLS 1.3 SHA-256 cipher suite (e.g. a SHA-384-only provider), which causes `moq-relay` (`auth::peer`) to drop the client certificate identity from auth requests.
- `listen::Config`, `listen::Resolved`, `connect::Config`, `connect::Resolved`, `tls::Listen`, `tls::Connect`, `cluster::listen::Config`, and `web::Https` are all `#[non_exhaustive]`.
- Note: open PR [moq-dev/moq#10667](https://github.com/moq-dev/moq/pull/10667) also edits `rs/moq-tokio/src/{listen.rs,tls.rs}` and `rs/moq-relay/src/{config.rs,relay.rs,uring.rs,web.rs}`; rebase/merge cleanly if it lands first.
- Overlap: [moq-crypto TLS client](/quest/0.22.x/moq-crypto-tls-client.md) delegates `tls::Connect::build` to `moq_crypto::tls::Client` (which accepts `provider: Option<Provider>`). If that quest lands first, thread `self.provider.clone()` into `moq_crypto::tls::Client` instead of constructing rustls inline in `Connect::build`.

Implementation guidance:
- Add `#[usage(skip)] #[serde(skip)] pub provider: Option<crate::crypto::Provider>` to `tls::Listen` (`rs/moq-tokio/src/tls.rs:1225`) and `tls::Connect` (`tls.rs:421`), resolving `provider.clone().unwrap_or_else(crate::crypto::provider)` everywhere TLS configs, cert resolvers, and self-signed identities are constructed.
- Add `#[usage(skip)] #[serde(skip)] pub provider: Option<moq_tokio::crypto::Provider>` to `moq_relay::web::Https` (`rs/moq-relay/src/web.rs:92`) and pass it into `build_https_config` (`web.rs:606-630`) so HTTPS and WSS listeners honor their own provider under the `web.https` role.
- Retain `Provider` on `PeerIdentity` (and `Certificates` / `Serve` where needed) so `PeerIdentity::fingerprint()` and `PeerIdentity::lineage()` use the listener/client's provider rather than falling back to the global default.
- Validate `crypto::sha(&provider)` when loading an mTLS policy (non-empty `root` / client-cert verification in `tls::Listen::load`), failing loudly at startup if the configured provider cannot compute SHA-256 peer fingerprints so an mTLS listener can never accept a client certificate and silently omit its identity from auth requests.
- Pass the resolved `Provider` into `driver::endpoint::Config.provider` in client `Bind::endpoint` (`rs/moq-tokio/src/quic/backend.rs:317`) so `kuic`'s `Arc::ptr_eq` invariant holds for custom client providers.
- Verify `moq-relay`'s cluster listener (`rs/moq-relay/src/cluster/listen.rs:107-112`), cluster dial config (`connect::Config`), HTTPS/WSS listener (`rs/moq-relay/src/web.rs:606-630`), and `io_uring` listener (`rs/moq-relay/src/uring.rs:145-155`) all propagate `provider` without dropping it during config resolution.
- Add integration tests proving: (1) two listeners in the same process enforce disjoint key-exchange/cipher providers (including HTTPS/WSS via `web.https.provider`); (2) a client with a matching vs mismatched custom provider succeeds vs fails handshake cleanly; (3) loading an mTLS listener with a provider lacking SHA-256 fingerprint support (e.g. SHA-384-only) is rejected at setup.
- Run `just api-diff --deny` to confirm additive-only compatibility.

Public API: additive `provider: Option<crypto::Provider>` on `moq_tokio::tls::Listen`, `moq_tokio::tls::Connect`, and `moq_relay::web::Https` (Rust-only). Wire: none.

## Closes

- [#11160](https://github.com/moq-dev/moq/issues/11160)

## Related

- [Expose reloading rustls client config and verifiers in moq-crypto](/quest/0.22.x/moq-crypto-tls-client.md) - delegates `moq_tokio::tls::Connect::build` to `moq_crypto::tls::Client`, which accepts `Option<Provider>`
