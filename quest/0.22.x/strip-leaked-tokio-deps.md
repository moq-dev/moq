# [S] Strip leaked tokio/runtime dependencies from poll-only Rust crates

## Goal

Remove unused `tokio`, `mp4-atom/tokio`, `reqwest`, and `kio/runtime` dependencies from poll-only and default builds, while preserving every public type and signature and keeping the dependency tree checked in CI.

Non-goals: restoring the deliberately retired `wasm32-unknown-unknown` target or adding a `wasm-js` feature, compiling desktop/server transport or hardware-media crates to WASM, removing `kio/runtime` from `moq-mux` where `catalog::wait`, `jitter`, and `linger` use it, or removing `std` across the workspace.

## Plan

Verified state on `main`:
- **Unused runtime/HTTP dependencies leak into poll-only builds**:
  - `rs/hang/Cargo.toml:28` enables `kio = { workspace = true, features = ["runtime"] }` even though `rs/hang/src/` never calls `kio::clock::now()` or `sleep()` and only uses `Wall`, `Pending`, and `Waiter`.
  - `rs/moq-mux/Cargo.toml:42,51` unconditionally enables `mp4-atom`'s `tokio` feature and a direct `tokio` dependency, neither of which is used outside `#[cfg(test)]` in `rs/moq-mux/src/`.
  - `rs/moq-hls/Cargo.toml:32,40,41,47` keeps `kio/runtime`, `reqwest`, `rind`, and `tokio` unconditional under `--no-default-features`, where `rs/moq-hls/src/lib.rs` compiles only `error.rs`.
  - `rs/moq-hls/src/error.rs:212-222` downcasts to `reqwest::Error`; the public `Error::Http(Arc<dyn Error + Send + Sync>)` shape must remain unchanged in `0.22.x`.

Implementation:
1. **Strip unused runtime/HTTP dependencies (`rs/hang/Cargo.toml`, `rs/moq-mux/Cargo.toml`, `rs/moq-hls/Cargo.toml`, `rs/moq-hls/src/error.rs`)**:
   - Remove `features = ["runtime"]` from `kio` in `rs/hang/Cargo.toml:28`.
   - Remove `"tokio"` from `mp4-atom` and the direct `[dependencies]` entry from `rs/moq-mux/Cargo.toml`; retain the dev-dependency used by tests.
   - In `rs/moq-hls`, gate the `reqwest::Error` downcast in `Error::status()` on `#[cfg(feature = "async")]` and move `reqwest`, `tokio`, `rind`, and `kio/runtime` behind `async` so `--no-default-features` stays dependency-minimal.
2. **Keep the dependency tree enforced**:
   - Extend the dependency-tree assertion in `sh/rs/net-tree.sh` to verify default `hang` and `moq-net` pull no `tokio`, and `moq-hls --no-default-features` pulls no `reqwest`.
3. **Verification**:
   - Run `sh/rs/net-tree.sh` and `just rs check`.

Public API: none. Wire: none.

## Related

- [Fix cross-OS compile breaks and platform parity gaps across relay, uring, tokio, and qmux](/quest/0.22.0/cross-platform-compile-and-os-parity.md) - companion target and feature hygiene
