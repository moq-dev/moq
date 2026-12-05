# [M] Remove third-party leaks and add semver fences in qmux, kuic-sock, kongest, and moq-auth

## Goal

Eliminate third-party crate type leaks from `qmux` and `moq-auth`, replace fixed-length array and sentinel surfaces in `kuic-sock` and `kongest`, and fence growing structs and enums with `#[non_exhaustive]` before `0.22.0` (and `0.1.0`/`0.8.0`) publishes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land all third-party leak removals, semver fences, and fixed-array/sentinel cleanups across `qmux`, `kuic-sock`, `kongest`, and `moq-auth` in `m2` (rejected: deferring to `m3`).

Scope:

1. **`qmux` (`rs/qmux`):**
   - Hide `tokio_tungstenite::WebSocketStream`, `MaybeTlsStream`, `tokio_rustls::TlsStream`, and `WsTransport` behind owned `qmux` wrapper types in constructors (`rs/qmux/src/ws.rs`, `rs/qmux/src/tls.rs`) so bumping `tokio-tungstenite` or `tokio-rustls` is never a semver break.
   - Resolve the three-way contradiction on `kuic::Limits::{send_rate, receive_rate}` handling across `qmux`.
   - Keep `TcpStats` in `qmux` (behind `SocketStats` if hidden from public API; do not move it into `kuic-sock`, which is QUIC-only and would add a `kuic-sock` dependency to `qmux`).
2. **`kuic-sock` (`rs/kuic-sock`):**
   - Replace `kuic_sock::demux::Discard::ALL: [Self; 4]` (`rs/kuic-sock/src/demux.rs:118`) with `&'static [Self]` so adding a discard reason is non-breaking.
   - Change `kuic_sock::shard::Config.count` from `u16` (which silently coerces `0 -> 1`) to `NonZeroU16`.
3. **`kongest` (`rs/kongest`):**
   - Add `#[non_exhaustive]` to the 8 public config/metrics structs in `rs/kongest/src/lib.rs:170-276` (check compatibility with open PR [moq-dev/moq#10637](https://github.com/moq-dev/moq/pull/10637) planning custom congestion controllers).
   - Change `kongest::Controller::on_probe_target(u64)` (which uses `0` as a sentinel for unset) to `Option<NonZeroU64>`.
4. **`moq-auth` (`rs/moq-auth`):**
   - Remove the public `impl From<Algorithm> for jsonwebtoken::Algorithm` (`rs/moq-auth/src/algorithm.rs:37`) so `jsonwebtoken` is not leaked in `moq-auth`'s public API (use a `pub(crate)` helper instead).
   - Make `KeySet.keys` private (preventing callers from constructing duplicate `kid`s; preserve safe accessor/builder methods).
   - Delete dead `Error::Other` and unused `KeySet::find_supported_key`.
   - Validate `Refusal::root` at construction/parse time.
   - Add `#[non_exhaustive]` to `moq_auth::{KeyMaterial, Peer, Scope, Permissions, Token}` so adding `KeyMaterial::Akp` in [auth-ml-dsa](/quest/m4/auth-ml-dsa.md) is additive rather than a breaking change.

Public API: breaking in `qmux`, `kuic-sock`, `kongest`, and `moq-auth` (list every migration in `## Impact`). Wire: none.

## Related

- [ML-DSA auth](/quest/m4/auth-ml-dsa.md) - benefits from `#[non_exhaustive]` on `moq_auth::KeyMaterial`
