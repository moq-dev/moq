# [S] Drop wiremock, duplicate tower-http 0.7, and direct chrono dev-dep

## Goal

Remove three small redundant Rust dependencies in one cleanup pass:
- `wiremock 0.6.5` from `rs/moq-auth` `[dev-dependencies]` (replaced by an `axum`
  test server (`axum` is already in `moq-auth`), dropping 4 exclusive crates and one
  of the last `base64 0.22.1` edges).
- `tower-http 0.7.1` from root `Cargo.toml` and `rs/moq-cli` (replaced by a ~20-line
  `axum` CORS middleware in `rs/moq-cli/src/web.rs`, eliminating duplicate
  `tower-http 0.7.1` alongside `reqwest`'s `0.6.11`).
- `chrono 0.4` from `rs/moq-tokio` `[dev-dependencies]` (used only in
  `rs/moq-tokio/examples/clock.rs`, replaced by `std::time::SystemTime` + tiny UTC
  formatter, removing the workspace's only direct dependency on unmaintained
  `chrono`).

Non-goals: removing `m3u8-rs` from `moq-hls` (kept as an independent differential
parser oracle), removing `dns-lookup` from `moq-tokio`, or dropping `RUSTSEC-2026-0543`
from `deny.toml` while transitive crates (`object_store`, `m3u8-rs`, `procfs`) still
pull `chrono`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ bundle the three
low-risk removals (`wiremock`, `tower-http 0.7`, direct `chrono`) into one `[S]`
cleanup quest while keeping `m3u8-rs` as an independent parser oracle (rejected:
dropping `m3u8-rs`; leaving duplicate `tower-http 0.7` and `wiremock` in place).

Implementation:

1. **`wiremock` (`rs/moq-auth`)**: replace `wiremock::MockServer` / `Mock` in
   `rs/moq-auth/src/client.rs:690-742` and `rs/moq-auth/tests/integration/no_proxy.rs:7-8`
   with a small `axum::Router` test helper (`moq-auth`'s dev-dep already enables the
   `serve` feature, which includes `axum`). Remove `wiremock = "0.6"` from
   `rs/moq-auth/Cargo.toml:74`.
2. **`tower-http 0.7` (`rs/moq-cli`)**: replace `tower_http::cors::CorsLayer` in
   `rs/moq-cli/src/web.rs:7-81` (only used for `--cors-origin` allowlist/wildcard +
   preflight `OPTIONS` + `Access-Control-Allow-Origin`/`Allow-Methods`/`Allow-Headers`,
   and `GET *` on `/certificate.sha256`) with a ~25-line `axum::middleware::from_fn`
   helper. Remove `tower-http` from root `Cargo.toml:246` and `rs/moq-cli/Cargo.toml`.
   Add unit tests covering wildcard, origin allowlist, disallowed origin, and
   `OPTIONS` preflight.
3. **`chrono` (`rs/moq-tokio`)**: rewrite `rs/moq-tokio/examples/clock.rs` (only
   needs Unix ms, `YYYY-MM-DD HH:MM:` formatting, `%S` formatting, and next-second /
   next-minute sleeps) using `std::time::SystemTime` + Howard Hinnant civil-from-days
   UTC conversion (~20 lines). Remove `chrono = "0.4"` from
   `rs/moq-tokio/Cargo.toml:111` and update the `chrono` comment in `deny.toml:34-39`
   to note zero direct workspace usage remains.
4. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`
   (and remove `.config/hakari.toml`'s `tower-http` exclude once `0.7.1` is gone).
   Verify `wiremock`, `deadpool`, `deadpool-runtime`, `assert-json-diff`, and
   `tower-http 0.7.1` disappear from `Cargo.lock`.
5. Run `cargo nextest run -p moq-auth -p moq-cli -p moq-tokio`,
   `cargo check -p moq-tokio --example clock`, and `just ci`.

Public API: none. Wire: none.
