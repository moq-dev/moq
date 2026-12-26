# [M] Seal third-party error types, From impls, and anyhow leaks behind typed crate errors

## Goal

Decouple published Rust crate semver from third-party dependency major bumps (`rustls`, `rustls-pki-types`, `rcgen`, `serde_json`, `base64`, `jsonwebtoken`, `reqwest`, `object_store`, `anyhow`) in `0.23` (`phase = "breaking"`) by removing third-party error payloads from public error enum variants, replacing public `impl From<ThirdPartyError>` conversions with crate-internal helpers, giving `moq-msf` its own `Error` enum, and settling `moq-relay`'s public `anyhow::Result` surface.

Non-goals:
- Hiding `mdns_sd::Error` from `moq_tokio::mdns::Error` (already tracked in [Upgrade mdns-sd to 0.23 and hide mdns_sd::Error](/quest/0.23/mdns-sd-023-hide-error.md)).
- Replacing intentional interop seam types in config/data signatures (`Arc<rustls::ClientConfig>`, `Arc<rustls::ServerConfig>`, `bytes::Bytes`, `url::Url`, `usage_rs`, `serde::Serialize`/`Deserialize`, `axum::Router` under feature-gated server routers).
- Re-exporting `bytes::Bytes` / `url::Url` ergonomics (discussed in [moq-dev/moq#14340](https://github.com/moq-dev/moq/pull/14340)).

## Plan

### Verified third-party error and `From` leaks on `main`

1. **`moq-crypto` leaks `rustls` / `rustls-pki-types` errors and `From<rcgen::Error>`**:
   - `rs/moq-crypto/src/tls/mod.rs:206` explicitly states *"so a dependency's error never reaches the public API"*, yet `pub enum Error` still exposes third-party types in 8 variants and 1 `From` impl:
     - `Read(#[source] rustls::pki_types::pem::Error)` (line 58)
     - `Key(#[source] rustls::pki_types::pem::Error)` (line 62)
     - `LoadKey { key, source: Box<rustls::Error> }` (line 71)
     - `AddRoot(#[source] rustls::Error)` (line 125)
     - `KeyMismatch { key, cert, source: Box<rustls::Error> }` (line 160)
     - `Rustls(#[from] rustls::Error)` (line 169)
     - `ClientVerifier(#[source] rustls::server::VerifierBuilderError)` (line 173)
     - `ServerVerifier(#[source] rustls::client::VerifierBuilderError)` (line 177)
     - `impl From<rcgen::Error> for Error` (line 198)
2. **`moq-tokio` leaks `rustls::server::VerifierBuilderError`**:
   - `rs/moq-tokio/src/quic/backend.rs:227`: `Error::ClientVerifier(#[source] rustls::server::VerifierBuilderError)` (right next to `Error::Client` at line 244, which deliberately flattens its dependency error to `String`).
3. **`moq-auth` leaks public `From` impls for 4 third-party error crates**:
   - `rs/moq-auth/src/error.rs:235-239, 267` defines `impl From<serde_json::Error>`, `impl From<base64::DecodeError>`, `impl From<jsonwebtoken::errors::Error>`, and `#[cfg(feature = "client")] impl From<reqwest::Error>` for `moq_auth::Error`, even though the comment at line 220 states *"so their crates stay out of this crate's public API"* and `Error::crypto` at line 261 already uses a `pub(crate)` helper!
4. **Public `impl From<serde_json::Error>` and `impl From<object_store::Error>` across media/archive crates**:
   - `rs/hang/src/error.rs:99` (`impl From<serde_json::Error> for hang::Error`)
   - `rs/moq-json/src/lib.rs:137` (`impl From<serde_json::Error> for moq_json::Error`)
   - `rs/moq-archive/src/error.rs:94,103` (`impl From<object_store::Error>` and `impl From<serde_json::Error>` for `moq_archive::Error`)
   - Note: `moq-hls` already uses `pub(crate) fn http(err: reqwest::Error)` (`rs/moq-hls/src/error.rs:269`), and `moq-hls`'s `Error::UrlParse(#[from] url::ParseError)` (`rs/moq-hls/src/error.rs:134`) can likewise be flattened if `moq-hls` survives `0.23`.
5. **`moq-msf` has no crate `Error` type and returns `serde_json::Error` directly**:
   - `rs/moq-msf/src/lib.rs:313` (`pub fn to_json(&self) -> Result<String, serde_json::Error>`) and `rs/moq-msf/src/lib.rs:326` (`impl FromStr for Catalog<E> { type Err = serde_json::Error; }`).
6. **`kuic` leaks `rustls` types in error enums** (`0.1.x` `kuic` group):
   - `rs/kuic/src/endpoint.rs:1993` (`ConnectError::Tls(rustls::Error)`) and `rs/kuic/src/config/mod.rs:35` (`ConfigError::MissingSuite(rustls::CipherSuite)`).
7. **`moq-relay` exposes `anyhow::Result` / `anyhow::Error` on 30+ public library entrypoints**:
   - `rs/moq-relay/src/relay.rs:38,144,672` (`Ready::wait`, `Relay::load`, `Relay::run`), `config.rs:270,302,387`, `auth.rs:143`, `cache.rs:164`, `cluster.rs:252`, `web.rs:284,385,548,622`, `internal.rs:186,353,387`, `shutdown.rs:88`, `size.rs:26`, `supervise.rs:57,171`, `cluster/{config,dial,link,start}.rs`.

### Implementation steps

1. **Flatten third-party payloads in `moq-crypto` and `moq-tokio`**:
   - Replace the 8 `rustls` / `rustls-pki-types` variant payloads in `rs/moq-crypto/src/tls/mod.rs:58-177` and `Error::ClientVerifier` in `rs/moq-tokio/src/quic/backend.rs:227` with `String` (built via the existing `message(err)` chain flattener) or opaque `Arc<dyn std::error::Error + Send + Sync>`, and change `impl From<rcgen::Error> for Error` to `pub(crate) fn rcgen(err: rcgen::Error) -> Self`. This also unlocks `Clone` on `moq_crypto::tls::Error` (if `std::io::Error` variants use `Arc<std::io::Error>` matching `moq-net`/`moq-hls`/`hang`).
2. **Replace public `From<ThirdPartyError>` impls with `pub(crate)` constructors (per `## Waiting`)**:
   - In `rs/moq-auth/src/error.rs:235-272`, replace `from_message!` public `From` impls (`serde_json::Error`, `base64::DecodeError`, `jsonwebtoken::errors::Error`) and `From<reqwest::Error>` with `pub(crate)` helper methods (matching `Error::crypto`), updating internal `?` sites with `.map_err(Error::...)`.
   - In `rs/hang/src/error.rs:99`, `rs/moq-json/src/lib.rs:137`, and `rs/moq-archive/src/error.rs:94,103`, replace `impl From<serde_json::Error>` / `impl From<object_store::Error>` with `pub(crate)` helpers (leaving `serde_json::Error` / `object_store::Error` out of those crates' public trait surfaces unless `From<serde_json::Error>` is kept per `## Waiting`).
3. **Add typed `moq_msf::Error`**:
   - Add `#[derive(Debug, Clone, thiserror::Error)] #[non_exhaustive] pub enum Error` and `pub type Result<T> = std::result::Result<T, Error>;` in `rs/moq-msf/src/lib.rs`, returning `moq_msf::Result<String>` from `Catalog::to_json` and using `Error` as `FromStr::Err` (converting `serde_json::Error` via a crate-private helper).
4. **Apply `## Waiting` decisions for `moq-relay` and `kuic`**:
   - Implement the chosen `moq_relay::Error` scope (keeping `anyhow` confined to `rs/moq-relay/src/main.rs` if option 1 is chosen) and `kuic` `rustls` error handling.
5. **Verify**:
   - Document all breaking error signature changes in each crate's `MIGRATE.md`, mark the PR `!`, and run `just check` and `just api-diff`.

Public API: breaking in `0.23` across `moq-crypto`, `moq-tokio`, `moq-auth`, `moq-msf`, `hang`, `moq-json`, `moq-archive` (and `moq-relay` / `kuic` per `## Waiting`). Wire: none.

## Waiting

- Maintainer: Which public `impl From<ThirdPartyError>` conversions should be removed in `0.23` (`rcgen`, `reqwest`, `jsonwebtoken`, `base64`, `object_store`, `serde_json`)?
  1. Remove all third-party From impls (Recommended) - replace every public `From<ThirdPartyError>` impl with crate-private `pub(crate) fn` constructors (matching `moq_auth::Error::crypto` and `moq_hls::Error::http`) so no dependency bump can break any crate's public trait surface.
  2. Keep From<serde_json::Error> and remove the rest - keep `impl From<serde_json::Error>` on JSON-oriented crates (`hang`, `moq-json`, `moq-auth`, `moq-archive`) as an accepted stable interop crate while removing `rcgen`, `reqwest`, `jsonwebtoken`, `base64`, and `object_store`.
  3. Remove only fast-moving 0.x crates - remove only `rcgen`, `reqwest`, `object_store`, and `jsonwebtoken` while keeping `base64` and `serde_json`.

- Maintainer: How should `moq-relay` replace `anyhow::Result` on its published library API in `0.23`?
  1. Typed moq_relay::Error across library API (Recommended) - introduce a typed `#[non_exhaustive] pub enum moq_relay::Error` across all public `moq-relay` library entrypoints (`Relay::load`, `Relay::run`, `Ready::wait`, `Config::load`, `Cluster::new`, `Web`, etc.) and confine `anyhow` to `rs/moq-relay/src/main.rs`.
  2. Programmatic APIs only - introduce `moq_relay::Error` on programmatic embedder APIs (`Relay`, `Cluster`, `Web`, `Auth`, `Cache`) while leaving CLI/process wrappers (`Config::load`, `supervise`) on `anyhow::Result`.
  3. Keep anyhow::Result - keep `anyhow::Result` as part of `moq-relay`'s public library API.

- Maintainer: Should `kuic::endpoint::ConnectError::Tls(rustls::Error)` (`rs/kuic/src/endpoint.rs:1993`) and `kuic::ConfigError::MissingSuite(rustls::CipherSuite)` (`rs/kuic/src/config/mod.rs:35`) also hide `rustls` types?
  1. Flatten rustls error payloads in kuic (Recommended) - flatten both payloads to descriptive `String` / `&'static str` values (matching `moq-crypto` and `moq-tokio`) so a `rustls 0.24` bump does not break `kuic`'s error enum surface.
  2. Keep rustls in kuic error variants - keep `rustls` directly in `kuic`'s error variants since `kuic::crypto` already exposes `Arc<rustls::ClientConfig>` / `Arc<rustls::ServerConfig>`.

## Related

- [Upgrade mdns-sd to 0.23 and hide mdns_sd::Error from moq_tokio::mdns::Error](/quest/0.23/mdns-sd-023-hide-error.md) - sibling third-party error hiding quest
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - companion `moq-relay` / `moq-tokio` / `moq-auth` surface cleanup
- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - companion `moq-relay` embedder API cleanup
- [Feature-gate embedded-unused HTTP, metrics, io_uring, and TOML stacks in moq-relay](/quest/0.23/relay-embedded-features.md) - companion `moq-relay` dependency cleanup
