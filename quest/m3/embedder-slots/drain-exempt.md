# [M] Two-phase shutdown so internal cluster links outlive the external drain cutoff

## Goal

A `moq-relay` embedder running blue/green slots can run a two-phase shutdown: a short external drain cutoff drains and closes external listeners (`listen`, tokio/`io_uring` QUIC workers, `web` WebSocket sessions) while keeping the internal `cluster.listen` peer listener, dialed cluster links, peer discovery, and cluster token rotation alive (and keeping `Relay::run` running) until long-lived gateway sessions finish and final shutdown runs.

Non-goals: reversing the terminal drain contract on either phase, or changing standalone `handoff.socket` behavior (which keeps one shutdown observer for both phases by default).

## Plan

Tracked in [moq-dev/moq#10291](https://github.com/moq-dev/moq/issues/10291) under the [embedder-slots](/quest/m3/embedder-slots/README.md) epic.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ redesign as a `[M]` two-phase shutdown using a separate internal/final `shutdown::Observer` supplied through a serde-skipped `Config` field (matching the 2026-12-01 `embedder-slots` rule that embedder-only inputs ride serde-skipped `Config` fields read by `Relay::load(config)`), owning `peers` (`cluster.listen`), dialed cluster links, `Mesh::apply`, cluster token rotation, redials, and `Relay::run` exit (rejected: single `shutdown_trigger` + embedder `Serving` holds; Drop).

Why a simple exemption flag does not work:
- `Relay::run_inner` (`rs/moq-relay/src/relay.rs:850-885`) unconditionally calls `cluster.close().await`, `server.close().await`, `peers.close().await`, and exits `Relay::run` (dropping `driver`, `web`, and `internal`) the moment external `shutdown.drained()` finishes.
- `peers.admission` (`rs/moq-relay/src/relay.rs:263`) shares external `shutdown.admission`, closing `cluster.listen` admission on external drain so a newly booted green slot cannot dial into the draining blue slot.
- `Mesh::apply` (`rs/moq-relay/src/cluster.rs:1574`) freezes peer reconciliation as soon as `shutdown.deadline().is_some()`, preventing blue from dialing a newly discovered green slot.
- Cluster token rotation (`rs/moq-relay/src/cluster.rs:2609`) and remote peer redials (`rs/moq-relay/src/cluster.rs:2729`) stop on external drain, breaking long gateway drains across token lifetimes or transient link blips.
- `Observer::drain_link` (`rs/moq-relay/src/shutdown.rs:439-457`) caps `link.drain(...)` at the external `window.deadline`.

Steps:
- Add an additive serde-skipped internal/final `shutdown::Observer` option on `Config` (for example under `cluster` or top-level shutdown config, defaulting to the relay's external `shutdown::Observer` when unset so standalone `moq-relay` and `handoff.socket` behavior stay identical).
- Wire `peers` (`cluster.listen` admission and accepted peer sessions), `cluster_options.shutdown` (dialed links, `Mesh::apply`, token rotation, redials, and `drain_link`), and `Relay::run_inner`'s exit wait to that internal/final observer:
  - When external `shutdown` drains, stop external listeners (`server`, `workers`, `uring`, external `web` WS) and cut external native-MoQ stragglers at the external `drain_timeout`, while `peers`, dialed cluster links, peer discovery, token rotation, and `Relay::run` stay alive until the internal/final observer drains.
  - When the internal/final observer drains, drain and close `peers`, dialed cluster links, `cluster`, `web`, and `internal`, then exit `Relay::run`.
- Verify no public `moq-relay` CLI or serde config break (`just api-diff`), and add paused-clock integration tests confirming:
  1. External connections cut at the short external drain deadline while existing dialed and accepted `cluster.listen` peer sessions stay active and `Relay::run` keeps serving.
  2. A new peer slot can still dial `cluster.listen` and be discovered/redialed while external drain is active.
  3. Triggering final shutdown drains and closes internal cluster links and exits `Relay::run` cleanly.

Public API: additive serde-skipped `Config` field in `moq-relay` (read by `Relay::load(config)`). Wire: none.

## Closes

- [#10291](https://github.com/moq-dev/moq/issues/10291)
