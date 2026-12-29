# [S] Give Cluster::connect a typed ConnectError and fix drain-race ordering

## Goal

Change `moq_relay::cluster::Cluster::connect` to return `Result<Dial, cluster::ConnectError>` with a `#[non_exhaustive]` `pub enum ConnectError` distinguishing `Draining` and `Closed` from invalid peer/config failures, fix the inconsistent static-validation and drain-race check ordering under `dialers.lock()`, update callers/tests and `rs/moq-relay/MIGRATE.md`, and keep `cluster.rs` exports clean and documented.

This is an embedder-boundary lifecycle classification (so callers reconciling peer topology at runtime can distinguish expected shutdown refusal from real configuration errors without matching error strings, not protocol or recovery control flow under `AGENTS.md`). `ConnectError` implements `std::error::Error + Display`, so callers using `anyhow::Result` can still propagate it with `?`.

Non-goals: exposing `shutdown::Observer::is_draining`, keeping an `anyhow::Error` downcast contract, or changing wire protocols.

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of [#14858](https://github.com/moq-dev/moq/issues/14858)): ✅ plan as an `[S]` breaking quest in `0.23` (`phase = "breaking"`) changing `Cluster::connect` to return `Result<Dial, cluster::ConnectError>` (`#[non_exhaustive]` with `Draining`, `Closed`, and an opaque/invalid failure variant for config/peer validation errors) and fixing the validation/drain-race check ordering under `dialers.lock()` (rejected: keeping `anyhow::Result<Dial>` with a downcastable `cluster::Stopping` source; closing under the opaque-error rule).

Verified state on `main`:
- `rs/moq-relay/src/cluster/dial.rs:683-726` returns `anyhow::Result<Dial>` with string errors `"cluster draining"` (`:686`) and `"cluster closed"` (`:698`, `:720`).
- `DialTarget::from_peer` and `self.configured` run before the `draining` check, while `self.peer_config`, `stats.check_clustered`, and `config.dialable` run between `draining` and `closed`, and `self.shared.shutdown.deadline()` is checked outside `self.shared.dialers.lock()`. This allows a drain starting between `:686` and `:696` to still register a peer and allows invalid inputs checked after `:686` to be masked as `Draining`.

Steps:

- **Define and export `cluster::ConnectError` (`rs/moq-relay/src/cluster/dial.rs`, `rs/moq-relay/src/cluster.rs:35-43`)**:
  - Define `#[derive(Debug, thiserror::Error)] #[non_exhaustive] pub enum ConnectError` (matching existing typed error enums in `rs/moq-relay/src/session.rs:532` and `rs/moq-relay/src/auth.rs:191`, and `rs/AGENTS.md`'s rule against leaking third-party types in public signatures) with rustdoc on the enum and every variant (for `#![warn(missing_docs)]`):
    - `Draining`: the cluster has started draining and no longer accepts new peer registrations.
    - `Closed`: the cluster has closed (including closed `DialersPhase` or poisoned `peers` lock).
    - A neutral catch-all variant (e.g., `Failed(String)`) for peer URL, missing dial template, stats, handoff bind-port, dialability, or transient socket bind (`config.init()`) failures, documenting that it can include retryable socket failures and preserving the full `{err:#}` cause chain.
  - Re-export `ConnectError` explicitly from `rs/moq-relay/src/cluster.rs`.
- **Fix validation and lifecycle check ordering (`rs/moq-relay/src/cluster/dial.rs:683-726`)**:
  - Run purely static input validation first (`DialTarget::from_peer`, `self.configured`, `self.peer_config`, `stats.check_clustered`, and the fixed-port handoff check) so invalid peer URLs, missing dial templates, or bad config are never masked as `ConnectError::Draining` or `ConnectError::Closed`.
  - Under `self.shared.dialers.lock()`, check both `DialersPhase::Open(state)` (returning `ConnectError::Closed` if closing) and `self.shared.shutdown.deadline().is_none()` (returning `ConnectError::Draining` if draining) **before** lifecycle-dependent checks (`config.dialable`, which inspects whether the listener's QUIC endpoint is still running and would otherwise misreport a shut-down relay as `Failed`), binding `shared_client`, or mutating `peers`. Note that `shutdown::Trigger::start` publishes via a watch channel without taking `dialers.lock()`, so checking `deadline()` under `dialers.lock()` narrows the window and orders draining against `close`; any concurrent late registration is harmless because `Mesh::apply` (`rs/moq-relay/src/cluster/mesh.rs:96`) ignores dial changes once draining.
  - Map `peers.write()` poison errors to `ConnectError::Closed`.
- **Update callers, tests, and migration notes**:
  - Update workspace callers and tests: `rs/moq-relay/src/cluster/tests.rs:52-141`, `rs/moq-relay/src/cluster/peer_test.rs:13`, `rs/moq-relay/src/cluster/links_test.rs:1160-1222`, `rs/moq-relay/tests/integration/embed.rs:518-767`, and `rs/moq-relay/tests/integration/cluster_peers.rs:34`.
  - Add tests covering `ConnectError::Draining`, `ConnectError::Closed` (including calling `connect` with a dialer whose server has closed so `config.dialable` does not mask `Closed`/`Draining` as `Failed`), invalid peer/template/config errors never being masked as `Draining`/`Closed` even when draining or closed, and `Display` / `?` conversion into `anyhow::Result`.
  - Document the breaking return-type change in `rs/moq-relay/MIGRATE.md` under `## 0.22 -> 0.23` and mark the implementation PR with `!`.
  - Run `just rs fast moq-relay`, `cargo doc --no-deps -p moq-relay`, and `quest gate just ci`.

Public API: breaking (`moq_relay::cluster::Cluster::connect` returns `Result<Dial, cluster::ConnectError>` instead of `anyhow::Result<Dial>`; adds `#[non_exhaustive]` `pub enum cluster::ConnectError`; lands in `phase = "breaking"`). Wire: none.

## Closes

- [#14858](https://github.com/moq-dev/moq/issues/14858)

## Related

- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - keeps `cluster.rs` explicit re-exports clean
