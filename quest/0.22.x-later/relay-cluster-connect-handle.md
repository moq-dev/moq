# [S] Programmatic Cluster::connect RAII peer handle in moq-relay

## Goal

Add `Cluster::connect(&self, peer: cluster::Peer) -> anyhow::Result<PeerHandle>` (returning an RAII handle that dials the peer while alive and stops/closes that dial on drop) so `moq-relay` embedders can drive dynamic cluster membership programmatically from `relay.cluster()` without writing runtime JSON files for `cluster.api.url`.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11156](https://github.com/moq-dev/moq/issues/11156). Placed in `0.22.x-later` as a Wave 2 patch-safe additive embedder API.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11156](https://github.com/moq-dev/moq/issues/11156)):
- ✅ Expose `Cluster::connect(&self, peer: cluster::Peer) -> anyhow::Result<PeerHandle>` as a per-peer RAII handle directly on `Cluster` (accessible from `relay.cluster()`, following "return handles over callbacks" and exposing no Tokio channel internals) (rejected: `peers: Option<tokio::sync::watch::Receiver<Vec<cluster::Peer>>>` on `cluster::Options`, which is unreachable from `Relay::load(config)` and leaks Tokio channel types; `Cluster::set_peers(&self, peers: Vec<cluster::Peer>)` bulk list setter).

Verified state on `main`:
- `rs/moq-relay/src/cluster.rs:906-1055` only dials static `config.connect`, `api.url` (HTTP 30s poll or file watch), and mDNS `lan`.
- `Cluster::start` (`rs/moq-relay/src/cluster.rs:2345-2353`) sets `can_dial = statics || lan` and returns standalone (`work: None`, no `Mesh`) when false. If an embedder calls `Cluster::connect` with empty `config.connect` and no `api.url`/`lan`, `Cluster` must still run its `Mesh` dial loop (whenever a dial template was attached via `with_connect`, which `Relay::load` always does) and handle peers added before or after `Cluster::start`/`Relay::run`.
- `cluster::Config`, `cluster::Options`, and `cluster::Peer` are all `#[non_exhaustive]`.
- Distinct from [Run custom peer links on moq-relay](/quest/0.22.x-later/relay-peer-link-runner.md) (`#11110`), which runs embedder-owned non-URL transports; this drives `moq-relay`'s built-in URL dialer and token rotation.

Implementation guidance:
- Add `Cluster::connect(&self, peer: Peer) -> anyhow::Result<PeerHandle>` (using a concise module-scoped name such as `cluster::PeerHandle` or `cluster::Dial`, consistent with `rs/moq-relay/src/cluster.rs` naming) that validates `peer` up front (same `DialTarget::from_peer` and `self.dialed(&target)` checks as static/`api.url` peers, failing loudly on malformed URLs or invalid policies, and ignoring/handling self-URL cleanly).
- Ensure `Mesh` starts and listens for programmatic peer handles whenever `self.shared.connect.is_some()` (or lazily wakes on the first `Cluster::connect`), so peers added before `Relay::run` or dynamically while running dial using the same `DialMap`, `cluster.token` rotation, cost/mount/import/export policies, and graceful `Cluster::close()` drain as `api.url` peers.
- Dropping a `PeerHandle` removes its registration and stops/closes that dial (if no other source such as static `connect`, `api.url`, `lan`, or another live handle still requests that peer); define clear precedence/refcounting when a peer is re-connected with updated cost/token/policy or overlaps static/`lan` peers.
- Also relax `Config::check_dials` (`cluster.rs:1070-1080`) only if needed (or document how `cluster.token` interacts with programmatic peers).
- Add integration tests verifying: (1) an embedded `Relay` with empty `cluster.connect` and no `api.url` connects to a peer via `relay.cluster().connect(peer)` and forwards broadcasts; (2) dropping the `PeerHandle` tears down the dial and withdraws routes; (3) invalid peer configs error synchronously from `connect()`.
- Run `just api-diff --deny` to confirm additive-only compatibility.

Public API: additive `Cluster::connect` and RAII handle type in `moq_relay::cluster` (Rust-only). Wire: none.

## Related

- [Run custom peer links on moq-relay](/quest/0.22.x-later/relay-peer-link-runner.md) - custom non-URL embedder peer links

## Closes

- [#11156](https://github.com/moq-dev/moq/issues/11156)
