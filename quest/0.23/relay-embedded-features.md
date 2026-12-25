# [M] Feature-gate embedded-unused HTTP, metrics, io_uring, and TOML stacks in moq-relay

## Goal

Gate `moq-relay`'s standalone server dependencies (HTTP/WebSocket server `web`: `axum`, `axum-server`, `tower-service`; Prometheus `/metrics` encoder `metrics`: `prometheus-client`; Linux `io_uring` workers `uring`: `moq-uring`; and TOML config parsing `toml`: `dep:toml`, `moq-tokio/toml`) behind Cargo features in `0.23` (`phase = "breaking"`), on by default for the `moq-relay` binary and opt-out via `default-features = false` for embedded library consumers (such as `kixel-ai/kixel.ai`) that run `moq_relay::Relay` in-process and serve their own HTTP.

Non-goals: redesigning `moq_relay::Config`'s programmatic hooks (tracked in [Move moq_relay::Config programmatic hooks onto a builder](/quest/0.23/relay-programmatic-builder.md)) or narrowing `moq-relay`'s crate root globs (tracked in [Narrow public crate roots](/quest/0.23/narrow-rust-crate-roots.md)); changing runtime behavior for default-feature builds or the `moq-relay` binary.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ gate `moq-relay`'s standalone HTTP (`axum`/`axum-server`), Prometheus metrics (`prometheus-client`), Linux `io_uring` (`moq-uring`), and `toml` stacks behind optional Cargo features in `0.23` (`phase = "breaking"`), enabled in `default` for the standalone binary and opt-out via `default-features = false` for embedders (rejected: breaking `moq-relay`'s unconditional `pub mod web` / config types during `0.22.x`).

Verified state on `main`:
- `rs/moq-relay/Cargo.toml:32-96`: defines only `_kixel`, `test-support`, and `jemalloc` (no `default` feature list); `axum`, `axum-server`, `prometheus-client`, `toml`, `tower-service`, and Linux `moq-uring` are unconditional.
- `rs/moq-relay/build.rs:1-16`: enables `cfg(uring)` unconditionally on supported Linux architectures.
- `rs/moq-relay/src/lib.rs`: exposes `pub mod web`, `pub mod runtime`, `pub mod stats`, `pub mod config`, and Linux `pub(crate) mod uring`.

Steps:

1. **Define server features in `rs/moq-relay/Cargo.toml` and `rs/moq-relay/build.rs`**:
   - Add `default = ["metrics", "toml", "uring", "web"]` with:
     - `web = ["dep:axum", "dep:axum-server", "dep:tower-service"]` (and evaluate whether `hyper`, `hyper-util`, `http-body`, `tokio-tungstenite`, `qmux`, or `reqwest` are also `web`-only vs used by cluster/auth HTTP clients; gate only what has no non-`web` caller).
     - `metrics = ["dep:prometheus-client"]`
     - `uring = ["dep:moq-uring"]` (in `rs/moq-relay/build.rs`, emit `cargo::rustc-cfg=uring` only when `CARGO_FEATURE_URING` is set on supported Linux targets; update `jemalloc = ["moq-tokio/jemalloc", "moq-uring?/_probe"]`).
     - `toml = ["dep:toml", "moq-tokio/toml"]`
   - Require the standalone binary's features on `[[bin]] name = "moq-relay"` (`required-features = ["metrics", "toml", "uring", "web"]`), and keep `[package.metadata.docs.rs]` documenting all public features.
2. **Gate modules and config wiring cleanly**:
   - `web`: gate `pub mod web` and HTTP listener startup in `rs/moq-relay/src/relay.rs`, `config.rs`, `listener.rs`, and `websocket.rs` (keeping in-process/QUIC `Relay` functional without `axum`/`axum-server`).
   - `metrics`: gate Prometheus text encoding (`prometheus-client`) in `rs/moq-relay/src/stats.rs` and `/metrics` route registration while keeping core stats/registry structs functional.
   - `uring`: rely on `cfg(uring)` (now gated on `feature = "uring"`) across `runtime.rs`, `relay.rs`, `uring.rs`, and `config.rs`.
   - `toml`: gate TOML file parsing/loading in `config.rs` on `feature = "toml"`.
   - Ensure `cargo check -p moq-relay --lib --no-default-features` and every individual feature (`web`, `metrics`, `uring`, `toml`) compile cleanly without dead-code warnings.
3. **Update workspace manifests and verify**:
   - Audit workspace `moq-relay` dependents (`rs/moq-cli`, `rs/moq-srt`, `rs/moq-webrtc`, `rs/moq-interop`) so tests and binaries enable the features they need.
   - Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Confirm `cargo tree -p moq-relay --lib --no-default-features -e normal` excludes `axum`, `axum-core`, `axum-server`, `matchit`, `prometheus-client`, `moq-uring`, `io-uring`, and `toml`, reporting before/after crate counts in the PR body.
   - Document breaking `default-features = false` changes in `rs/moq-relay/MIGRATE.md`, mark the PR title with `!`, and run `just rs features`, `just api-diff`, and `just ci`.

Public API: breaking (gates `moq_relay::web`, Prometheus metrics encoding, Linux `io_uring` runtime, and TOML config loading behind optional Cargo features in `0.23`). Wire: none.

## Closes

- [#14058](https://github.com/moq-dev/moq/issues/14058)

## Related

- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - companion `0.23` embedder config cleanup
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - companion `0.23` `moq-relay` crate-surface cleanup
- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - sibling `0.23` feature-default cleanup
- [Feature-gate mdns-sd and reqwest in moq-tokio](/quest/0.23/tokio-mdns-and-http-cert-features.md) - gates `mdns` and `http-cert` in `moq-tokio` while keeping both enabled for default `moq-relay`
