# [S] Track per-peer reconnects, disconnect timestamps, and state-transition logs in moq-relay cluster

## Goal

`moq_relay::cluster`'s outbound peer registry (`Nodes`) and observer track per-peer reconnection counts (`reconnects`) and disconnect timestamps (`last_disconnected`) across retries and replaced dials, and emit structured state-transition `tracing` events carrying credential-free `peer`, `state`, and `reconnects` (keeping per-peer labels off `/metrics` and adding no periodic log timer loop or `--internal-listen` endpoint on `moq`) so both embedders and `moq --cluster-connect` supervisors detect degraded redundancy.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11994](https://github.com/moq-dev/moq/issues/11994)):
- ✅ Track per-peer reconnect counts and disconnect timestamps in `moq_relay::cluster`'s outbound peer registry/observer and emit structured state-transition `tracing` logs carrying `peer`, `state`, and `reconnects` (rejected: adding a periodic CLI log timer or `--internal-listen` `/nodes` on `moq`; exposing per-peer gauges/counters on `moq-relay` `/metrics`; closing as duplicate of [#11983](https://github.com/moq-dev/moq/issues/11983)).
- ✅ Reject reserved `/.cluster` paths (`Cluster::is_lan_path`) in `DialTarget::from_peer` with a credential-free error, keep `PeerKey` unchanged and `from_lan_peer` separate, drop the duplicate raw-URL dial log in `run_remote_session`, conceal reserved paths in `Peer::Debug`, and reject reserved node URLs before LAN advertisement (rejected: redacting `/.cluster/<credential>` in `PeerKey` formatting; leaving static `/.cluster` peer URLs accepted unchanged).

Verified state on `main` (`2f7773b6e6`):
- `rs/moq-relay/src/nodes.rs:34-39` (`Peer`) tracks only live `connections: BTreeMap<u64, (u64, moq_tokio::Transport)>` and `last_connected: Option<kio::clock::Instant>`, with no `reconnects` counter, no `last_disconnected` timestamp, and no state-transition logging; `Nodes::snapshot` (`rs/moq-relay/src/nodes.rs:106-123`) builds the `/nodes` JSON (`Node` at lines 50-60).
- `rs/moq-relay/src/cluster.rs:2941-3000` (`supervise_remote` / `run_remote`) wraps `run_remote_once` in a retry loop whose retry warning (`rs/moq-relay/src/cluster.rs:2991`: `tracing::warn!(%err, "cluster peer error; will retry")`) omits the `peer` field (unlike `supervise_remote` at line 2953). `run_remote_session` (`rs/moq-relay/src/cluster.rs:3118-3150`) forwards `Leg` lifecycle observations via `dial.observe(live.id, &live.observation)` and opens overlapping replacement legs on token renewal (`Leg::retire` at `rs/moq-relay/src/cluster.rs:1640-1646`).
- `rs/moq-tokio/src/connection.rs:574-596,818-827` (`Observation`) reports `connects: u64` (incremented on both reconnects after `Lifecycle::Offline` and live GOAWAY migrations from `Lifecycle::Live`), `last_connected: Option<kio::clock::Instant>`, and `phase: Phase`.
- `rs/moq-cli/src/args.rs:550-586` (`MoqSide::cluster`) and `rs/moq-cli/src/main.rs:505-526` (`spawn_moq`) embed `moq_relay::cluster::Cluster` directly for `moq --cluster-connect`, so structured `tracing` events emitted from `moq_relay::cluster` / `Nodes` surface automatically in both `moq-relay` and `moq`.
- `rs/moq-relay/src/cluster/key.rs:18-52` (`PeerKey::canonicalize`) strips userinfo, query, and fragments, but preserves URL path segments; LAN dials carry credentials on `/.cluster/<credential>` (`rs/moq-relay/src/cluster.rs:501`). `run_remote_session` (`rs/moq-relay/src/cluster.rs:3034-3038`) currently emits a duplicate raw-address dial log alongside the peer-key log in `dialer` (`rs/moq-relay/src/cluster.rs:1690`), and `Peer::Debug` (`rs/moq-relay/src/cluster.rs:108-122`) formats `RedactedUrl` before validation.
- [Expose push-capable outbound peer connectivity observer on moq_relay::cluster::Cluster](/quest/0.22.x/relay-cluster-peer-observer.md) plans the push-capable outbound peer observer handle for [#11983](https://github.com/moq-dev/moq/issues/11983); this quest complements that observer cleanly in either landing order and shares the same `/.cluster` peer validation rule.

Implementation guidance:
- **Per-peer reconnect count and disconnect timestamp (`rs/moq-relay/src/nodes.rs`, `rs/moq-relay/src/cluster.rs`, optionally `rs/moq-tokio/src/connection.rs`)**:
  - Track `reconnects: u64` and `last_disconnected: Option<kio::clock::Instant>` per peer inside `Nodes` under its existing single `State` lock (retaining both across disconnects, `run_remote` retries, and replaced dials, and retiring them only on `Nodes::retain`):
    - Initial connect after entering `Nodes`: `reconnects` remains `0`, `last_disconnected` remains `None`, peer transitions to `up`.
    - Connected-to-disconnected transition (peer's live `connections` drop from non-empty to empty via `Dial::observe` or `Dial::disconnected` / `Drop`): record `last_disconnected` using the disconnect timestamp captured on the connection (`Observation`) when available, falling back to `Some(kio::clock::now())` when a dial ends without one, and transition to `down`.
    - Disconnected-to-connected recovery (peer's live `connections` rise from empty to non-empty after a prior connect, whether from `moq_tokio::Connection`'s inner reconnect, `run_remote`'s retry loop, or a replaced `Dial`): increment `reconnects` and transition to `up`.
    - Handle fast disconnect+reconnect cycles inside `moq_tokio::Connection` that coalesce between two `Leg::changed()` polls (where `Lifecycle` moved `Live -> Offline -> Live` before `observe` ran) without falsely counting healthy GOAWAY handovers (`Lifecycle::Live -> Lifecycle::Live`, which also bumps `Observation::connects` at `rs/moq-tokio/src/connection.rs:578-586`) or overlapping healthy replacement dials (token-renewal handoffs at `rs/moq-relay/src/cluster.rs:3137-3145` and `DialMap` replacements where `connections` never drops to empty). If needed to distinguish unseen offline recoveries cleanly, add an additive disconnect timestamp/counter field on `#[non_exhaustive] moq_tokio::connection::Observation`.
  - Expose `reconnects` and `last_disconnected_seconds_ago` additively on `/nodes` JSON `Node` (without breaking existing fields, so operators have a readout regardless of landing order), store `reconnects` and `last_disconnected` on `Nodes`, and expose them on the `#[non_exhaustive]` Rust observer snapshot from [Expose push-capable outbound peer connectivity observer on moq_relay::cluster::Cluster](/quest/0.22.x/relay-cluster-peer-observer.md) once that observer has landed (or have that observer expose them from `Nodes` if it lands after this quest).
- **Structured state-transition `tracing` events and credential redaction (`rs/moq-relay/src/nodes.rs`, `rs/moq-relay/src/cluster.rs`, `rs/moq-relay/src/cluster/key.rs`)**:
  - Emit structured `tracing` events on actual peer connectivity transitions only (never on a periodic timer loop, and never on redundant observations of the same state), carrying `peer` (credential-free canonical identity), `state` (`"up"` / `"down"`), and `reconnects` (`tracing::info!` on `up`, `tracing::warn!` on `down`).
  - Add `peer = %target.key` (credential-free) to the retry warning at `rs/moq-relay/src/cluster.rs:2991` so log monitors correlating retries never lose the peer identity.
  - Enforce the shared reserved-path validation rule across static, API, and programmatic peers:
    - After `key::normalize` in `DialTarget::from_peer`, reject `Cluster::is_lan_path(url.path())` with an error that omits the supplied URL (preserving ordinary paths and `/.clusterish`).
    - Keep `PeerKey` equality and canonicalization unchanged, and preserve `DialTarget::from_lan_peer`'s separate credential-free `peer.id` identity and temporary credential-bearing dial URL.
    - Delete the duplicate raw-address dial log in `run_remote_session` (`rs/moq-relay/src/cluster.rs:3034-3038`) and rely on the existing peer-key log (`rs/moq-relay/src/cluster.rs:1690`); ensure `Peer::Debug` conceals reserved paths before validation, and reject reserved node URLs before LAN advertisement.
  - Keep `/metrics` free of per-peer labels/series and add no `--internal-listen` or periodic log timer to `moq`.
- **Verification**:
  - Unit tests in `rs/moq-relay/src/nodes.rs` (using `kio::clock::Manual`) covering:
    1. Never-connected peer (`reconnects == 0`, `last_disconnected == None`, userinfo/query stripped).
    2. Initial connect (`reconnects == 0`, `last_disconnected == None`, `state = "up"` event) and disconnect -> reconnect across `observe`, `Dial::disconnected`, and replaced dials (`last_disconnected` recorded, `reconnects == 1`, structured `down` and `up` events with `peer`, `state`, and `reconnects`).
    3. Overlapping healthy replacement dial (token renewal / `DialMap` replacement): stays `up` with unchanged `reconnects` and `last_disconnected` and no spurious `down`/`up` log churn.
    4. Coalesced fast offline->online recovery inside a single `Connection` between polls.
    5. Peer retirement (`Nodes::retain`) clears history cleanly.
    6. Reserved `/.cluster` validation regressions: normalized reserved paths rejected in `DialTarget::from_peer` (while ordinary paths and `/.clusterish` succeed), credential-free errors and logs (including `Peer::Debug` and absence of raw-URL dial logs), unchanged API topology after invalid updates, stable LAN identity across credential rotation, and `/nodes` + observer snapshot agreement.
  - Integration test dialing two local relays where stopping and restarting one relay transitions only that peer `down` -> `up` with `reconnects == 1` while the other peer remains `up` with `reconnects == 0`.
  - Run `just api-diff --deny rust` to confirm additive-only public API compatibility.

Public API: additive `reconnects` and `last_disconnected` fields on `moq_relay::cluster`'s outbound peer snapshot/observer (and optionally an additive disconnect field on `#[non_exhaustive] moq_tokio::connection::Observation`); no `/metrics` changes, no CLI flags. Wire: none.

## Related

- [Expose push-capable outbound peer connectivity observer on moq_relay::cluster::Cluster](/quest/0.22.x/relay-cluster-peer-observer.md) - push-capable observer handle sharing the same `Nodes` backing store and `/.cluster` peer validation
- [Programmatic Cluster::connect RAII peer handle in moq-relay](/quest/0.22.x/relay-cluster-connect-handle.md) - complementary programmatic dial registration handle

## Closes

- [#11994](https://github.com/moq-dev/moq/issues/11994)
