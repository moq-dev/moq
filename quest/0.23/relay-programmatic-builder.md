# [M] Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth

## Goal

Programmatic embedder hooks (`#[serde(skip)]` fields currently mirrored in `moq_relay::Config`'s 19-field `Programmatic` shadow struct, such as `cluster_shutdown`, `stats.registry`, `resolver`, `provider`, and `acme_tls_alpn01`) move off the CLI/TOML `Config` struct onto a dedicated `Relay::builder(config)` / runtime options struct, and `moq_crypto::tls::Listen` collapses its three parallel client-auth fields (`any_client_cert`, `require`, `root`) into a single enum so invalid combinations are unrepresentable.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ defer refactoring `moq_relay::Config`'s `Programmatic` shadow struct to `0.23` so `moq.pro` stays unbroken during `0.22.x` (rejected: breaking `moq_relay::Config` / `moq.pro` before `0.22.1`; leaving the fragile 19-field mirror indefinitely).

Steps:
- `rs/moq-relay/src/config.rs` & `lib.rs`: introduce a `Relay::builder(config)` (or `Runtime` options struct) owning non-serializable embedder hooks (`cluster_shutdown`, `stats.registry`, TLS `provider` / `resolver`, `acme_tls_alpn01`, etc.), delete `struct Programmatic`, and keep `moq_relay::Config` purely serializable CLI/TOML config.
- `rs/moq-crypto/src/tls/mod.rs`: replace the three parallel fields `any_client_cert: bool`, `require: bool`, `root: Vec<PathBuf>` (and their runtime `ConflictingClientRoots` / `RequireRoots` checks) with a typed client-auth enum (for example `ClientAuth::{None, Roots { roots, require }, Any { require }}`).
- Coordinate downstream updates in `moq-dev/moq.pro` (file a follow-up issue in `moq-dev/moq.pro` when landing).
- Mark PR with `!` and document migration under `## Impact` for `MIGRATE.md`.

Public API: breaking in `moq-relay` and `moq-crypto`. Wire: none.

## Related

- [Clean up unpublished relay, auth, tokio, and crypto APIs](/quest/0.22.0/cleanup-relay-auth-crypto-apis.md) - cleaned up the rest of the unpublished relay/crypto APIs in `0.22.0`
