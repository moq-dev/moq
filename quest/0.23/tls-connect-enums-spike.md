# [M] Spike: Separate flat CLI/TOML flags from programmatic moq_crypto::tls::Connect Trust and ClientIdentity enums

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether separating CLI/TOML flat flags (`--connect-tls-root`, `--connect-tls-system-roots`, `--connect-tls-fingerprint`, `--connect-tls-insecure`, `--connect-tls-cert`, `--connect-tls-key`) from the programmatic Rust `moq_crypto::tls::Connect` struct (replacing `Connect`'s conflicting boolean/path bags at `rs/moq-crypto/src/tls/mod.rs:436-585` with typed `Trust` and `ClientIdentity` enums mirroring `tls::Listen` in [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md)) eliminates invalid TLS configuration states in Rust while preserving flat CLI/TOML ergonomics.

Because this is an **API-shape spike**, build the full change in a draft PR, inspect the real before/after diff across `moq-crypto`, `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-rtmp`, and `moq-ffi`, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: changing CLI flags or TOML config keys, changing `tls::Listen` (handled by [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md)), or changing TLS wire/handshake behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: separate flat CLI/TOML flags from programmatic `moq_crypto::tls::Connect` using typed `Trust` and `ClientIdentity` enums so CLI/TOML ergonomics stay unchanged while invalid Rust TLS configs become unrepresentable (rejected: changing the TOML config schema to tagged enums too).
- ✅ Treat this API shape as a spike and evaluate after implementation whether the CLI-vs-programmatic split stays clean and avoids duplicating config structs awkwardly before merging or dropping.

Steps:

1. **Split programmatic `tls::Connect` from flat CLI/TOML config (`rs/moq-crypto/src/tls/mod.rs`)**:
   - Define typed programmatic enums:
     - `Trust`: e.g., `System` (default), `Roots { first: PathBuf, rest: Vec<PathBuf>, system: bool }` (or a non-empty list type, so `paths = []` with `system = false` is unrepresentable rather than failing at `build()` with `Error::NoRoots`), `Fingerprints { first: String, rest: Vec<String> }` (non-empty pin set), `Insecure`, eliminating conflicting `insecure` + `root`/`fingerprint` and empty-trust states at compile time.
     - `ClientIdentity`: e.g., `None`, `Files { cert: PathBuf, key: PathBuf }`, `Memory(Identity)`, eliminating unpaired `cert`-without-`key` and `identity` + `cert`/`key` conflicts at compile time.
   - Give programmatic `tls::Connect` typed `trust: Trust`, `identity: Option<ClientIdentity>`, `host_name: Option<String>`, `provider: Option<crypto::Provider>`, and `reload: Option<ReloadTrigger>`.
   - Keep a flat CLI/TOML struct (e.g., `tls::ConnectConfig` / `cli::TlsConnect`) carrying the exact existing `usage` + `serde` flat fields (`--connect-tls-*`) with `TryInto<tls::Connect>` validation at the CLI/TOML parse boundary (deleting `#[usage(skip)] #[serde(skip)]` programmatic fields from the CLI/TOML struct!).
2. **Migrate workspace callers (`moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-rtmp`, `moq-ffi`)**:
   - Verify CLI flags and TOML parsing remain 100% backwards compatible (existing CLI/TOML tests pass unchanged).
   - Simplify programmatic callers (`moq-relay/src/http_client.rs`, `moq-relay/src/cluster/remote.rs`, `moq-rtmp/src/dial.rs`, tests) to construct `Trust` / `ClientIdentity` directly.
3. **Verify**: run `just check` across the Rust workspace (and `just test interop --all` if `moq-ffi` changes).
4. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after diffs for both CLI/TOML parsing and programmatic Rust callers, whether separating `ConnectConfig` from `Connect` adds unwanted boilerplate or cleanly mirrors `relay-programmatic-builder.md`, and whether any hot-reload behavior (`ReloadTrigger`) complicates `Trust`/`ClientIdentity`.
   - Add a `Maintainer:` decision under PR `## Waiting` (keep & merge / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-crypto` and re-exporting crates (`moq-tokio`, `moq-uring`; CLI flags and TOML schema unchanged; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - sibling `0.23` `moq-crypto` `tls::Listen` enum cleanup
- [Spike: Replace MoqClientConfig conflict bags with MoqSessionOrigins, MoqBound, and MoqTlsTrust/Identity in moq-ffi](/quest/0.23/ffi-client-config-enums-spike.md) - sibling FFI TLS/client config spike
