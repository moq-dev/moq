# [M] Prepare Phase 1 moq crates for wasm32-wasip1

## Goal

The Phase 1 browser crate set (`rs/qmux`, `rs/moq-auth`, `rs/moq-stats`, `rs/moq-net`, `rs/hang`, `rs/moq-json`, and `rs/moq-msf`) compiles cleanly for `wasm32-wasip1` with zero `wasm-bindgen`, zero native runtime/socket dependencies when built with its browser feature set, and zero breaking public API changes during `phase = "additive"`, guarded by an automated `wasm32-wasip1` compile and dependency-absence check in CI.

Non-goals: adding `wasm-bindgen` or `web-sys`, porting `rs/moq-e2ee` (scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md); `rs/moq-auth` already exercises `rind` on `wasm32-wasip1`), wiring `rust2-web-transport` browser adapters (covered by [browser-transport-adapter](/quest/0.23/rust2-wasm/browser-transport-adapter.md)), shipping npm packages or retiring `js/` packages (covered by [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), or changing wire formats.

## Plan

Follows the 2026-12-17 maintainer decision on [moq-dev/moq#12466](https://github.com/moq-dev/moq/issues/12466) and `kixel-ai/rust2`'s `quest/m0/web/README.md` to make the Phase 1 Rust crates ready for `wasm32-wasip1` immediately in `0.22.x` so `rust2`'s `quest/m0/web/moq-browser.md` gate can advance its `moq` pin while `version.json` stays `phase = "additive"`. `rs/moq-e2ee` is intentionally omitted because [delete-e2ee](/quest/0.23/delete-e2ee.md) (decided 2026-12-10, maintainer) deletes it in `0.23`.

Implementation:

1. **`rs/qmux` (per [moq-dev/moq#12466](https://github.com/moq-dev/moq/issues/12466)):**
   - Add additive Cargo features keeping all existing native transports in `default` (so `qmux`'s default public API stays 100% backwards-compatible under `just api-diff --deny`), gating `tokio-tungstenite`, `tokio-rustls`, `rustls`, `rustls-platform-verifier`, `moq-crypto/provider`, `tokio`, `tokio-util`, `kio/runtime`, and the native transport modules (`tcp`, `tls`, `unix`, `ws`, `transport::Stream`, and `transport::WsTransport`).
   - Update workspace consumers (`rs/moq-relay`, `rs/moq-tokio`) to enable the native transport features they use (since root `Cargo.toml` already sets `qmux = { default-features = false }`).
   - With `--no-default-features`, ensure the sans-IO `kuic` QMux `Session`, `Driver<T>`, `Transport`, `Config`, `Version`, `Limits`, and `Error` compile cleanly on `wasm32-wasip1` over any pluggable `qmux::transport::Transport`. Type-erase `WebSocketError` (e.g., `Arc<dyn std::error::Error + Send + Sync>`) or gate only its tungstenite constructor so `Error::WebSocket` compiles without `tokio-tungstenite` while preserving `Clone + Debug + Display + Error::source` and remaining usable by browser WebSocket adapters.
2. **`rs/moq-auth`:**
   - Verify JWT/claims/grants/leases build cleanly on `wasm32-wasip1` with `--no-default-features` and `--no-default-features --features async` (which already exclude `client` and `serve`, dropping `reqwest`, `tokio`, `rustls`, `rustls-platform-verifier`, `moq-crypto`, and `axum`). Fix any `wasm32-wasip1` target issues across `rind`, `rind-jsonwebtoken`, `jsonwebtoken`, `pkcs1`, `pkcs8`, and `fs.rs`.
3. **`rs/moq-stats`:**
   - Remove the unused `tokio = { workspace = true, features = ["rt"] }` entry from `rs/moq-stats/Cargo.toml` `[dependencies]` (every `tokio::` call in `rs/moq-stats/src/` is already inside `#[cfg(test)]`).
   - Decouple `kio/runtime` so counter publishing (`Producer`/`Publisher`) and consumption (`Consumer`/`aggregate::Consumer`) compile cleanly on `wasm32-wasip1` without requiring Tokio runtime internals (relying on `kio`'s ambient clock / `LiveDeadlines` without `kio/runtime`).
4. **Verify and fix the remaining Phase 1 crates on `wasm32-wasip1`:**
   - Confirm `rs/moq-net`, `rs/hang`, `rs/moq-json`, and `rs/moq-msf` compile cleanly for `wasm32-wasip1` without Tokio or `wasm-bindgen` (including auditing `rs/hang/Cargo.toml`'s unconditional `kio/runtime`, `rs/moq-net` / `rs/kixel-net` `async` vs `kio/runtime`, `kio`'s `unsafe` feature on `wasm32`, `flate2` `zlib-rs` with `runtime_detection`, and `rand`/`uuid`).
   - Preserve all existing default feature sets and public exports on native targets so `just api-diff --deny` passes.
5. **Keep `wasm32-wasip1` green in CI:**
   - Add `"wasm32-wasip1"` to `flake.nix`'s `rust-cross` target list (keeping it out of the default dev shell, matching `aarch64-apple-ios` and `x86_64-pc-windows-msvc`).
   - Wire both a `cargo check --locked --target wasm32-wasip1 --lib` (or clippy) pass AND a `cargo tree --locked --target wasm32-wasip1 -e normal` dependency-absence check forbidding native runtime/socket crates (`tokio`, `tokio-tungstenite`, `tokio-rustls`, `rustls-platform-verifier`, `reqwest`) for the Phase 1 browser feature set into `sh/rs/cross-lint.sh` / `rs/justfile` (and `sh/rs/select.sh` when any Phase 1 crate changes) so neither compile breaks nor native-runtime regressions can slip in.
6. Refresh `Cargo.lock`, `cargo hakari generate`, and `just rs cargo-nix`, and run `just check` plus `just api-diff --deny` and the new `wasm32-wasip1` check.

Public API: additive Cargo feature gates only (default features preserve all existing published exports). Wire: none.

## Related

- [#12466](https://github.com/moq-dev/moq/issues/12466) - parent issue for rust2-wasm browser cutover and JS protocol port retirement
- [rust2-wasm browser cutover](/quest/0.23/rust2-wasm/README.md) - `0.23` epic consuming this crate prep
- [Delete moq-e2ee, js/e2ee, and the E2EE draft](/quest/0.23/delete-e2ee.md) - explains why `rs/moq-e2ee` is omitted from Phase 1 prep
