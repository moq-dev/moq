# [S] Add custom ServerCertVerifier hook on tls::Connect and leaf SPKI on PeerIdentity / moq_auth::Peer

## Goal

Embedders dialing peers with self-signed device certificates (such as Ed25519 peer meshes) can plug an `Arc<dyn rustls::client::danger::ServerCertVerifier>` into `moq_crypto::tls::Connect` (re-exported by `moq-tokio`) and read the verified leaf certificate's base64-encoded DER `SubjectPublicKeyInfo` (`spki`) from `moq_crypto::tls::PeerIdentity` and `moq_auth::Peer` (mirrored in `@moq/auth`), while reusing existing `Listen::any_client_cert` for optional self-signed client certificates and `Admissions`-time authorization.

Non-goals: adding a custom `ClientCertVerifier` hook on `moq_crypto::tls::Listen` (`Listen::any_client_cert` already verifies handshake possession of the leaf key and hands the peer to `Admissions`), changing CLI flags or TOML config schemas, changing `moq-ffi` bindings, or breaking any `0.22` public API or frozen wire format.

## Plan

Decided 2026-12-27 (Maintainer, `quest/0.22.x/tls-custom-verifier-and-peer-spki.md`, [#14319](https://github.com/moq-dev/moq/issues/14319)):

- ✅ Plan narrowed in `quest/0.22.x/` as strictly additive `0.22.x` work:
  1. Add a programmatic `ServerCertVerifier` hook on `moq_crypto::tls::Connect` (re-exported by `moq-tokio`, consumed via `rustls::ClientConfig` by `moq-uring`), mutually exclusive with `root`, `system_roots`, `fingerprint`, and `insecure`.
  2. Expose verified leaf SPKI (`SubjectPublicKeyInfo`) as standard base64-encoded DER on `moq_crypto::tls::PeerIdentity` and `moq_auth::Peer`, populated by `moq-relay` and mirrored in `js/auth` (`@moq/auth`).
  3. Reuse existing `moq_crypto::tls::Listen::any_client_cert` (PR `#8988`) for optional self-signed client certificates with TLS handshake signature verification and `Admissions`-time authorization (rejected: adding a custom `ClientCertVerifier` hook on `Listen`).
  4. Document `0.23` migration alignment with [tls-connect-enums-spike](/quest/0.23/tls-connect-enums-spike.md), [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md), and [moq-auth-rattle](/quest/0.23/moq-auth-rattle/README.md).

Steps:

1. **Programmatic `ServerCertVerifier` hook on `moq_crypto::tls::Connect` (`rs/moq-crypto/src/tls/mod.rs`, `rs/moq-tokio/src/tls.rs`, `rs/moq-relay/src/config.rs`)**:
   - Add an additive programmatic-only field on `moq_crypto::tls::Connect` (automatically re-exported by `moq-tokio::tls::Connect`; `moq-uring` consumes the built `rustls::ClientConfig`):
     ```rust
     #[usage(skip)]
     #[serde(skip)]
     pub verifier: Option<Arc<dyn rustls::client::danger::ServerCertVerifier>>,
     ```
   - In `Connect::verification` / `Connect::build_with`, add a `Verification::Custom(Arc<dyn rustls::client::danger::ServerCertVerifier>)` branch and reject combining `verifier` with `insecure == Some(true)`, `!fingerprint.is_empty()`, `!root.is_empty()`, or `system_roots == Some(true)` using a new `#[non_exhaustive]` `Error` variant (e.g., `Error::ConflictingVerifier`). Allow `system_roots == Some(false)` with `verifier`, matching `insecure` and `fingerprint`.
   - Disable TLS session resumption (`tls.resumption = rustls::client::Resumption::disabled()`) whenever `Verification::Custom` is active in `Connect::build_with`, so a redial never skips `verify_server_cert` via a cached session ticket after a custom verifier revokes a peer key (add a test beside `reloadable_identities_disable_resumption`).
   - Keep `Connect::peer` returning `Some(PeerIdentity::new(provider, chain, &[], false))` when `verifier` is set (same unrooted semantics as `fingerprint`).
   - Update `allows_http_bootstrap` in `rs/moq-tokio/src/tls.rs` to require `connect.verifier.is_none()` so an insecure `http://` fingerprint fetch never weakens or overrides a custom verifier, and set `policy.pinned = !config.tls.fingerprint.is_empty() || config.tls.verifier.is_some()` in `rs/moq-tokio/src/client.rs` so a GOAWAY cannot redirect a custom-verified dial to another host.
   - Preserve `connect.tls.verifier` in `moq-relay`'s `Programmatic` shadow struct (`rs/moq-relay/src/config.rs`) across `Config::load` merges, keep `connect.tls.verifier` intact in `rs/moq-relay/src/cluster/remote.rs` (`peer_config`) rather than letting a discovered peer's advertised `fingerprint` replace it, and add a `"verifier"` case to `auth_trust_is_independent_from_mesh_verification` in `rs/moq-relay/src/http_client.rs` proving custom mesh verifiers do not leak into HTTP auth/cluster-API clients.
   - Add unit and integration tests covering valid custom verification, rejection on verifier failure, disabled session resumption, every conflicting `Connect` flag combination, `allows_http_bootstrap`, `policy.pinned`, `peer_config` verifier precedence, and `Connect::peer`.

2. **Verified leaf SPKI on `PeerIdentity`, `moq_auth::Peer`, `moq-relay`, and `@moq/auth` (`rs/moq-crypto/`, `rs/moq-auth/`, `rs/moq-relay/`, `js/auth/`)**:
   - In `rs/moq-crypto/src/tls/x509.rs`, expose `pub(super) fn spki(&self) -> Option<&'a [u8]>` on `Certificate`, validating `SubjectPublicKeyInfoRef::from_der(self.key).is_ok()` and returning the raw DER TLV `self.key`.
   - Add `base64 = { workspace = true, optional = true }` under the `tls` feature in `rs/moq-crypto/Cargo.toml` and add `pub fn spki(&self) -> Option<String>` on `moq_crypto::tls::PeerIdentity` returning standard RFC 4648 base64 (`base64::engine::general_purpose::STANDARD`) of the leaf's DER `SubjectPublicKeyInfo` (`None` when the chain is empty or the leaf does not parse).
   - In `rs/moq-auth/src/request.rs`, add `#[serde(default)] pub spki: Option<String>` on `Peer` (already `#[non_exhaustive]` and `#[serde_with::skip_serializing_none]`), initialized to `None` in `Peer::new`, documenting standard base64-encoded DER `SubjectPublicKeyInfo`.
   - In `rs/moq-relay/src/auth.rs` (`peer`), populate `peer.spki = identity.spki()`.
   - In `js/auth/src/contract.ts`, add `spki: z.optional(z.string())` to `PeerSchema`, refresh `js/auth/api/index.api.md`, and add matching Rust/JS round-trip and legacy-omission tests in `rs/moq-auth/src/request/test.rs` and `js/auth/src/contract.test.ts` (including an end-to-end `Listen::any_client_cert` + Ed25519 self-signed leaf SPKI test in `rs/moq-relay` or `rs/moq-tokio`).

3. **`0.23` migration note**:
   - When [tls-connect-enums-spike](/quest/0.23/tls-connect-enums-spike.md) splits `Connect` into typed `Trust` and `ClientIdentity` enums, fold `Connect::verifier` into a `Trust::Custom(Arc<dyn rustls::client::danger::ServerCertVerifier>)` variant so the `#[usage(skip)]` field and its runtime conflict check disappear cleanly.
   - When [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md) deletes `moq-relay`'s `Programmatic` shadow struct, move `connect_verifier` onto the builder/runtime options alongside the other programmatic TLS hooks.
   - When [moq-auth-rattle](/quest/0.23/moq-auth-rattle/README.md) graduates `moq_auth`'s authorization core, `Peer::spki` remains a hand-written JSON/contract fact outside the Rattle decision core, preserving Rust and `@moq/auth` parity.

4. **Verify**:
   - Run `just check`, `just rs test`, `just js test`, and `just ci` (confirming `just api-diff --deny` passes in `phase = "additive"`).

Public API: additive in `moq-crypto` (`Connect::verifier`, `Error::ConflictingVerifier`, `PeerIdentity::spki`), `moq-tokio` (re-export of `Connect` and `PeerIdentity`), `moq-auth` (`Peer::spki`), and `@moq/auth` (`PeerSchema.spki` / `Peer.spki`). Wire: additive optional JSON field `tls.spki` on `moq_auth::Request` (omitted when absent; ignored by older servers).

## Closes

- [#14319](https://github.com/moq-dev/moq/issues/14319)

## Related

- [Spike: Separate flat CLI/TOML flags from programmatic moq_crypto::tls::Connect Trust and ClientIdentity enums](/quest/0.23/tls-connect-enums-spike.md) - folds `Connect::verifier` into `Trust::Custom` in `0.23`
- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - moves `connect_verifier` off `moq-relay`'s `Programmatic` shadow struct in `0.23`
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.23/moq-auth-rattle/README.md) - keeps `Peer::spki` aligned across Rust `moq-auth` and `@moq/auth`
