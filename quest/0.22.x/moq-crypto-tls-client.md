# [M] Expose reloading rustls client config and verifiers in moq-crypto

## Goal

Expose the reloading rustls client-certificate resolver, custom and platform root server verifier, and `rustls::ClientConfig` builder (with session resumption disabled whenever watched files make it reloadable) behind additive, QUIC-free `moq-crypto` features (`tls`, plus optional `watch`), and delegate `moq_tokio::tls::Connect::build` (and Android platform-verifier init) to `moq_crypto::tls` so HTTP-only callers drop `kuic`, `qmux`, `moq-net`, and `moq-tokio` without breaking any `moq-tokio` caller.

## Plan

Imported 2026-12-11 from [moq-dev/moq#11321](https://github.com/moq-dev/moq/issues/11321). Placed in `0.22.x` as a patch-safe additive library API (`version.json` `phase = "additive"`).

Decided 2026-12-11 (maintainer, `/quest-import` of [moq-dev/moq#11321](https://github.com/moq-dev/moq/issues/11321)):
- ✅ Expose a lean `moq_crypto::tls` client-config and reloader API (no `usage-rs`, `Deprecated`, `rcgen`, `Identity`, or `Listen`) behind optional `moq-crypto` features, with `moq_tokio::tls::Connect` delegating to it (rejected: moving the full `tls` module (`Connect`/`Error`/`Deprecated`/`Identity`) into `moq-crypto` or a new `moq-tls` crate; deferring QUIC feature-gating of `moq-tokio` to `0.23`).

Verified state on `main`:
- `rs/moq-crypto/Cargo.toml` has two off-by-default features (`cpu`, `provider`) and zero async or QUIC dependencies (`just rs no-async` verifies `moq-crypto --no-default-features --features provider` compiles no coroutines).
- `rs/moq-tokio/src/tls.rs` implements all dial-side pieces inline: `parse_fingerprint` (`:190`), `read_certs`/`read_roots`/`load_key_pair` (`:196-244`), `IdentityResolver` and `ReloadingClientCert` (`:357-411`), `CustomRoots` and `Reloading<T>` (`:681-801`), `Connect::build` (`:1009-1050`, enabling TLS 1.3 and TLS 1.2 and disabling `resumption` while reloadable), `root_server_verifier`/`build_root_server_verifier` (`:1059-1128`, using `rustls-platform-verifier` plus Android's `ANDROID_INITIALIZED` and `webpki-roots` fallback), `init_android` (`:1206`), `ReloadingServerVerifier` (`:1903-1958`), `NoCertificateVerification` (`:2033-2068`), and `FingerprintVerifier` (`:2073-2124`).
- `rs/moq-tokio/src/watch.rs:67-197` (`callback` and `Filter`) uses only `std` and `notify` with no `tokio` dependency (only `watch::Files` at `:19-62` uses `tokio::sync::mpsc`). It watches parent directories, handles Kubernetes `..data` symlink swaps, and filters out read/open events to prevent self-triggering reload storms.
- `rustls-platform-verifier` and `webpki-roots` in `rs/moq-tokio/Cargo.toml` are used only by `build_root_server_verifier` and `init_android` in `rs/moq-tokio/src/tls.rs`.
- Overlap with [tokio-per-config-crypto-provider](/quest/0.22.x/tokio-per-config-crypto-provider.md): that quest adds `pub provider: Option<crate::crypto::Provider>` to `moq_tokio::tls::Connect` (plus `tls::Listen` and `moq_relay::web::Https`). Giving `moq_crypto::tls::Client` `pub provider: Option<crate::provider::Provider>` (defaulting to `crate::provider::provider()`) from the start lets both quests land in either order with no API churn: if this quest lands first, `Connect::build` passes `provider: None` and `tokio-per-config-crypto-provider` threads `self.provider.clone()`; if `tokio-per-config-crypto-provider` lands first, this quest threads `self.provider.clone()` directly.

Implementation guidance:
- **Features and dependencies (`rs/moq-crypto/Cargo.toml`)**:
  - Add additive, off-by-default features following `moq-crypto`'s existing feature chain:
    - `tls = ["provider", "rustls/tls12", "dep:hex", "dep:rustls-platform-verifier", "dep:thiserror", "dep:tracing", "dep:jni", "dep:webpki-roots"]` (with `jni` and `webpki-roots` optional under `[target.'cfg(target_os = "android")'.dependencies]`, matching `rs/moq-tokio/Cargo.toml:98-105`). Enabling `rustls/tls12` here preserves `Connect::build`'s TLS 1.3 + TLS 1.2 support for HTTPS and WebSocket callers.
    - `watch = ["tls", "dep:notify"]` so `notify` is never compiled unused and `moq-crypto` stays completely sync (no `tokio`, `usage-rs`, `serde`, `rcgen`, `kuic`, `qmux`, or `moq-net`).
  - Update `rs/moq-tokio/Cargo.toml`: enable `moq-crypto = { workspace = true, features = ["provider", "tls"] }`, wire `watch = ["moq-crypto/watch"]`, and drop direct `notify`, `rustls-platform-verifier`, and `webpki-roots` dependencies (keeping `jni` on Android for `moq_tokio::tls::init_android` and `moq_tokio::tls::Error::AndroidInit`).
- **Public API (`rs/moq-crypto/src/tls.rs`, gated on `#[cfg(feature = "tls")]`)**:
  - Keep the API lean, strict-typed with discriminated enums (so mutually exclusive trust and client-auth modes are unrepresentable), `#[non_exhaustive]` where appropriate, and fully documented (`#![warn(missing_docs)]`):
    - `Error` (`#[non_exhaustive]`, `thiserror::Error`) and `Result<T>`: only client-TLS error variants (`Open`, `Read`, `Key`, `LoadKey`, `KeyMismatch`, `Empty`, `EmptyRoots`, `NoRoots`, `NoSha256`, `Fingerprint`, `FingerprintLength`, `AddRoot`, `ServerVerifier`, `Watch`, `Rustls`, and `#[cfg(target_os = "android")] AndroidInit`). Omit `Deprecated`, `Rcgen`, and `Listen`-only variants.
    - `Trust` (`#[non_exhaustive]` enum, `Default` = `System { custom: Vec::new() }`):
      - `System { custom: Vec<PathBuf> }` (platform/system roots, plus any extra custom PEM root files)
      - `Custom(Vec<PathBuf>)` (custom PEM root files only; empty `Vec` rejected at build time via `Error::NoRoots`)
      - `Fingerprints(Vec<[u8; 32]>)` (pinned leaf SHA-256 digests; empty `Vec` rejected via `Error::NoRoots`)
      - `Insecure`
      Expose `Trust::verifier(&self, provider: Provider) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>>` (or equivalent constructor) so callers needing a standalone verifier can build one directly.
    - `ClientAuth` (`#[non_exhaustive]` enum, `Default` = `None`):
      - `None`
      - `Files { cert: PathBuf, key: PathBuf }` (loads initial pair and hot reloads when `watch` is enabled)
      - `Key(Arc<rustls::sign::CertifiedKey>)` (fixed in-memory key, used by `moq_tokio::tls::Connect::identity`)
    - `Client` (`#[non_exhaustive]`, `Default`): fields `pub trust: Trust`, `pub client_auth: ClientAuth`, `pub provider: Option<Provider>` (constructed via `Client::default()` + field assignment or builder methods since it is `#[non_exhaustive]`), and `pub fn build(&self) -> Result<rustls::ClientConfig>`. Configures TLS 1.3 + TLS 1.2 and sets `resumption = rustls::client::Resumption::disabled()` whenever `cfg!(feature = "watch")` and either `ClientAuth::Files` or non-empty custom root paths (`Trust::System { custom }` or `Trust::Custom`) make the config reloadable.
    - Standalone reusable items: reloading `ClientCertResolver` (implements `rustls::client::ResolvesClientCert` from `(provider, cert, key)` paths, retaining the last valid pair across missing, malformed, or mismatched writes), `parse_fingerprint(&str) -> Result<[u8; 32]>`, and `#[cfg(target_os = "android")] pub fn init_android(env: &mut jni::Env, context: jni::objects::JObject) -> Result<()>`.
    - Shared `notify`-free sync watcher and reloader handles:
      - `Watcher`: opaque handle keeping the OS file watch alive (no-op when `watch` is disabled), constructed with `Watcher::new(paths: &[PathBuf], changed: impl FnMut() + Send + 'static) -> Result<Self>` (reporting failures via `Error::Watch(String)`, leaking no `notify` types).
      - `Reloading<T: ?Sized + Send + Sync + 'static>`: generic sync reloader built on `Watcher`, constructed from `(paths, initial, material, build)` where `build` returns `std::result::Result<Arc<T>, E>` (`E: fmt::Display`) and exposing `current(&self) -> Arc<T>`.
      Keep `notify` private inside `moq-crypto` and preserve `rs/moq-tokio/src/watch.rs`'s parent-directory watching, Kubernetes `..data` symlink tracking, read/open event filtering, post-watch `resync()`, and serialized `Mutex` reloads retaining last-known-good state on transient failures.
- **Delegation in `moq-tokio` (`rs/moq-tokio/src/tls.rs`, `rs/moq-tokio/src/watch.rs`, `rs/moq-tokio/src/quic/backend.rs`)**:
  - `moq_tokio::tls::Connect::build` keeps CLI/TOML validation (`refuse_deprecated()`, `host_name` check, `DisableVerifyWithTrust`, `FingerprintWithRoots`, `ConflictingClientAuth`, `IncompleteClientAuth`), builds a `moq_crypto::tls::Client`, delegates `.build()`, and maps known `moq_crypto::tls::Error` variants into existing `moq_tokio::tls::Error` variants with a wildcard fallback arm (e.g. `Error::Rustls(rustls::Error::General(err.to_string()))`) so `moq_crypto::tls::Error` stays `#[non_exhaustive]` across crates while `moq-tokio`'s public API and error behavior stay identical.
  - `moq_tokio::tls::init_android` delegates to `moq_crypto::tls::init_android` so `moq-ffi`'s `JNI_OnLoad` initializes the single shared `ANDROID_INITIALIZED` flag read by `moq_crypto::tls`'s root verifier.
  - `moq_tokio::tls::parse_fingerprint` delegates to `moq_crypto::tls::parse_fingerprint`, and `rs/moq-tokio/src/quic/backend.rs:503` reuses `moq_crypto::tls::Trust::Fingerprints` so `FingerprintVerifier` is not duplicated.
  - `moq_tokio::watch::Files` wraps `moq_crypto::tls::Watcher` around its capacity-1 `tokio::sync::mpsc` channel, and `moq_tokio::tls::Listen`'s `ReloadingClientVerifier` reuses `moq_crypto::tls::Reloading<dyn rustls::server::danger::ClientCertVerifier>`, removing the duplicated `watch::callback`/`Filter`, `util::Watcher`, and `Reloading<T>` code from `moq-tokio`. Move the sync watcher and Kubernetes-rotation tests from `rs/moq-tokio/src/watch.rs` to `rs/moq-crypto` alongside the watcher core.
  - Keep `Listen`, `Identity`, `Serve`, `Certificates`, `PeerIdentity`, `KeyLog`, `Connect`, `ConnectDeprecated`, and `watch::Files` in `moq-tokio`.
- **Verification**:
  - Add unit and integration tests in `rs/moq-crypto` covering custom/platform/fingerprint/insecure server verification, client-cert loading and key-mismatch rejection, `resumption` disabled iff `cfg!(feature = "watch")` and reloadable files are configured, and live file rotation (cert/key rotation, custom root rotation, transient malformed/mismatched write retaining last-known-good, and Linux Kubernetes symlink swap without log-write reload storms).
  - Verify existing `moq-tokio` and `moq-relay` (`http_client.rs`, `tls.rs`) tests pass unchanged.
  - Verify dependency isolation: `cargo tree --locked -p moq-crypto --no-default-features --features tls,watch -e normal` contains none of `kuic`, `qmux`, `moq-net`, `moq-tokio`, `tokio`, `usage-rs`, `rcgen`, or `reqwest`.
  - Update `rs/justfile` (`no-async`) to also check `sh/rs/coroutines.sh moq-crypto -- --no-default-features --features tls,watch` and `cargo doc --locked -p moq-crypto --no-deps --all-features` with `RUSTDOCFLAGS="-D warnings"`, and update `rs/moq-crypto/README.md`, workspace-hack, and `rs/Cargo.nix` (`just fix`).
  - Run `just api-diff --deny` to confirm additive-only compatibility (`moq-crypto` adds `tls`/`watch` API; `moq-tokio` public API is unchanged).

Public API: additive `moq_crypto::tls` module behind optional `tls` and `watch` features on `moq-crypto` (Rust-only); `moq-tokio` public API is unchanged. Wire: none.

## Closes

- [#11321](https://github.com/moq-dev/moq/issues/11321)

## Related

- [Per-listener and per-client CryptoProvider](/quest/0.22.x/tokio-per-config-crypto-provider.md) - adds `provider` to `moq_tokio::tls::Connect`; `moq_crypto::tls::Client` accepts `Option<Provider>` so both compose cleanly in either order
