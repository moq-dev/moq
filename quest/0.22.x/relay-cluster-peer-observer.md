# [S] Expose push-capable outbound peer connectivity observer on moq_relay::cluster::Cluster

## Goal

`moq_relay::cluster::Cluster` exposes a push-capable, credential-free snapshot and change-notification observer handle for configured outbound peers backed by the existing `Nodes` registry (bounded by currently configured peers) so embedders observe disconnects, reconnects, and peer list changes directly without polling `/nodes`.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11983](https://github.com/moq-dev/moq/issues/11983)):
- ✅ Push-capable Rust observer handle on `moq_relay::cluster::Cluster` backed by `Nodes` (rejected: both Rust observer and `/metrics` gauge; `/metrics` gauge only; keeping `/nodes` HTTP polling).
- ✅ Reject reserved `/.cluster` paths (`Cluster::is_lan_path`) in `DialTarget::from_peer` with a credential-free error, keep `PeerKey` unchanged and `from_lan_peer` separate, drop the duplicate raw-URL dial log in `run_remote_session`, conceal reserved paths in `Peer::Debug`, and reject reserved node URLs before LAN advertisement (rejected: redacting `/.cluster/<credential>` in `PeerKey` formatting; leaving static `/.cluster` peer URLs accepted unchanged).

Verified state on `main`:
- `rs/moq-relay/src/nodes.rs` (`pub(crate) struct Nodes`) already tracks every configured outbound peer keyed by canonical, credential-free `PeerKey`, along with live sessions (`conn` id + `moq_tokio::Transport`) and `last_connected: Option<kio::clock::Instant>`, retaining entries across disconnects/retrying/replacement dials and retiring them on `Nodes::retain` (`rs/moq-relay/src/cluster.rs:1593,1599`).
- `Cluster` (`rs/moq-relay/src/cluster.rs:1715-1770`, accessible to embedders via `Relay::cluster()` at `rs/moq-relay/src/relay.rs:496`) holds `pub(crate) nodes: crate::nodes::Nodes` on `Shared`, which today is wired only to the internal HTTP `/nodes` handler (`rs/moq-relay/src/internal.rs:250,473`).
- `Nodes` currently uses a plain `Arc<Mutex<State>>` with no change notification; `rs/moq-relay` uses `kio` (`kio::Producer` / `poll_*` with `#[cfg_attr(feature = "async", kio::wrapper)]`) rather than exposing Tokio channel types in public APIs.
- Open PR [#11910](https://github.com/moq-dev/moq/pull/11910) ([Programmatic Cluster::connect RAII peer handle in moq-relay](/quest/0.22.x/relay-cluster-connect-handle.md)) controls dial registration lifetime only and does not report session connectivity state.

Implementation guidance:
- **Public observer API (`rs/moq-relay/src/cluster.rs`, `rs/moq-relay/src/nodes.rs`)**:
  - Expose an additive accessor on `Cluster` (e.g., `pub fn peers(&self) -> Peers` or `pub fn nodes(&self) -> Nodes` in `moq_relay::cluster`, keeping names short and module-scoped) returning a cloneable handle that can read the current snapshot and await state changes (following `rs/AGENTS.md`'s `poll_*(&kio::Waiter)` + `#[kio::wrapper]` convention, never exposing `tokio::sync::watch` or callbacks).
  - Define public `#[non_exhaustive]` snapshot/peer/connection structs carrying the canonical credential-free peer identity (`String`, matching `/nodes` redaction of userinfo/query/tokens), active sessions (`id: u64`, `transport: moq_tokio::Transport`), and last-connected timestamp/age (preferring an exact monotonic/optional timestamp or elapsed duration consistent with `Nodes`, while keeping `/nodes`'s JSON schema unchanged).
  - Enforce the shared reserved-path validation rule across static, API, and programmatic peers:
    - After `key::normalize` in `DialTarget::from_peer`, reject `Cluster::is_lan_path(url.path())` with an error that omits the supplied URL (preserving ordinary paths and `/.clusterish`).
    - Keep `PeerKey` equality and canonicalization unchanged, and preserve `DialTarget::from_lan_peer`'s separate credential-free `peer.id` identity and temporary credential-bearing dial URL.
    - Delete the duplicate raw-address dial log in `run_remote_session` (`rs/moq-relay/src/cluster.rs:3034-3038`) and rely on the existing peer-key log (`rs/moq-relay/src/cluster.rs:1690`); ensure `Peer::Debug` conceals reserved paths before validation, and reject reserved node URLs before LAN advertisement.
  - Back the observer directly on `Nodes` (for example moving `State` into a `kio::Producer<State>` or incrementing a revision under the single `Nodes` lock and waking waiters only when membership or session connectivity actually changes: `dial`, `observe` phase/session changes, `disconnected`, `retain`, and shutdown). Keep memory strictly bounded by the currently configured outbound peers (no unbounded event queue).
  - Reuse the same `Nodes` backing store for `/nodes` so HTTP and embedded Rust callers observe identical state with one lock.
- **Verification**:
  - Add unit and cluster tests covering every lifecycle transition:
    1. Never-connected / retrying target (visible immediately with empty connections and no `last_connected`, userinfo/query stripped).
    2. Initial connect and disconnect -> reconnect (waiters wake on each transition, peer stays visible with empty connections while retrying and retains `last_connected`).
    3. Overlapping replacement dials where the older dial closes while the replacement stays connected (peer remains connected with only the surviving session).
    4. Removal from configuration (`retain`) -> peer disappears and waiters wake.
    5. Cluster shutdown -> peers clear / observer terminates cleanly without hanging waiters.
    6. Reserved `/.cluster` validation regressions: normalized reserved paths rejected in `DialTarget::from_peer` (while ordinary paths and `/.clusterish` succeed), credential-free errors and logs (including `Peer::Debug` and absence of raw-URL dial logs), unchanged API topology after invalid updates, stable LAN identity across credential rotation, and `/nodes` + observer snapshot agreement.
  - Run `just api-diff --deny` to verify additive-only public API compatibility.

Public API: additive observer handle and `#[non_exhaustive]` peer snapshot types on `moq_relay::cluster::Cluster` (Rust-only). Wire: none.

## Related

- [Track per-peer reconnects, disconnect timestamps, and state-transition logs in moq-relay cluster](/quest/0.22.x/relay-cluster-peer-reconnects.md) - sibling reconnect tracking and state-transition logging sharing the same `Nodes` backing store and `/.cluster` peer validation
- [Programmatic Cluster::connect RAII peer handle in moq-relay](/quest/0.22.x/relay-cluster-connect-handle.md) - complementary programmatic dial registration handle (does not report session connectivity)

## Closes

- [#11983](https://github.com/moq-dev/moq/issues/11983)
