# [L] Move moq_relay programmatic hooks onto Relay::builder and type moq_crypto::tls::{Connect, Listen}

## Goal

Make `moq_relay::Config` pure serializable `PartialEq` CLI/TOML data by moving all programmatic embedder hooks (`#[serde(skip)]` fields currently mirrored in `moq_relay::Config`'s 19-field `Programmatic` shadow struct, plus the future CID generator and external-socket slots) onto `Relay::builder(config)`, and make invalid TLS configurations unrepresentable in `moq-crypto` by replacing flat boolean/vec conflict bags on both `moq_crypto::tls::Listen` (`ClientAuth` enum) and programmatic `moq_crypto::tls::Connect` (`Trust` and `ClientIdentity` enums, keeping flat CLI/TOML flags separated behind `tls::cli`).

Non-goals: changing CLI flags or TOML config schema for TLS or `moq-relay`, or wiring `cid-generator` / `external-sockets` themselves (tracked in [cid-generator](/quest/0.23/cid-generator.md) and [external-sockets](/quest/0.23.x/external-sockets.md), which build on `Relay::builder(config)`).

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ defer refactoring `moq_relay::Config`'s `Programmatic` shadow struct to `0.23` so `moq.pro` stays unbroken during `0.22.x`.

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ commit directly to both `Relay::builder(config)` (eliminating `struct Programmatic` and every `#[serde(skip)]` hook field from `moq_relay::Config` so `Config` derives `PartialEq` and hosts [cid-generator](/quest/0.23/cid-generator.md) and [external-sockets](/quest/0.23.x/external-sockets.md) on the builder instead of `#[serde(skip)]` fields) AND typed `moq_crypto::tls::{Connect, Listen}` enums (folding `tls-connect-enums-spike` directly in as settled work rather than a throwaway spike) (rejected: keeping `#[serde(skip)]` hooks on `Config`; spiking `tls::Connect` separately).

Steps:

1. **`Relay::builder(config)` (`rs/moq-relay/src/config.rs`, `rs/moq-relay/src/relay.rs`, `rs/moq-relay/src/lib.rs`)**:
   - Introduce `Relay::builder(config)` (returning `relay::Builder`) owning all non-serializable embedder hooks: `cluster_shutdown`, `stats.registry`, `stats.observer`, TLS `provider` / `resolver`, `acme_tls_alpn01`, and `auth` programmatic callbacks, with `.build()` / `.load()`.
   - Delete `struct Programmatic` and every `#[serde(skip)]` hook field from `moq_relay::Config` and `moq_relay::stats::Config`, deriving `PartialEq` on pure data config structs.
   - Keep `Relay::load(config)` as a thin convenience wrapper calling `Relay::builder(config).load()` for pure-config callers.
2. **Typed `moq_crypto::tls::Listen` and `moq_crypto::tls::Connect` (`rs/moq-crypto/src/tls/`)**:
   - On `tls::Listen`: replace `any_client_cert: bool`, `require: bool`, `root: Vec<PathBuf>` (and their runtime `ConflictingClientRoots` / `RequireRoots` checks) with a typed `ClientAuth` enum (e.g. `ClientAuth::{None, Roots { roots, require }, Any { require }}`), keeping flat CLI/TOML flags parsed cleanly into it.
   - On `tls::Connect`: separate flat CLI/TOML flags (`tls::cli::Connect` / `TryInto<tls::Connect>`) from programmatic `tls::Connect`, replacing conflicting flat fields (`disable_verify`, `root`, `system_roots`, `fingerprint`, `cert`, `key`, `certs`, `key_der`) with typed `Trust` (`System`, `Roots { roots, system }`, `Fingerprints(Vec<...>)`, `Insecure`) and `ClientIdentity` (`None`, `Files { cert, key }`, `Der { certs, key }`) enums (avoiding empty-trust ambiguity).
   - Update `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, `libmoq`, and `moq-auth` callers and tests.
3. **Verify & document**:
   - Coordinate downstream updates in `moq-dev/moq.pro` and `kixel-ai/kixel.ai` when upgrading to `0.23`.
   - Mark the PR title with `!`, document every breaking migration under `## Impact` for `MIGRATE.md`, and run `just check`, `just rs features`, `just api-diff`, and `just test interop --all`.

Public API: breaking in `moq-relay` (`Relay::builder(config)`, pure `PartialEq` `Config`, deleted `#[serde(skip)]` fields) and `moq-crypto` (typed `tls::Listen` `ClientAuth` and `tls::Connect` `Trust`/`ClientIdentity` enums, separated CLI flag adapter). Wire: none.

## Related

- [Composable CidGenerator across kuic, moq-tokio, moq-uring, and moq-relay](/quest/0.23/cid-generator.md) - attaches `moq-relay` CID generator onto `Relay::builder(config)`
- [Externally bound listener sockets for moq-tokio, moq-uring, and moq-relay](/quest/0.23.x/external-sockets.md) - attaches externally bound sockets onto `Relay::builder(config)` additively in `0.23.x`
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - builds on pure `PartialEq` `Config`
