# [M] Expose verified peer TLS chain identity on PeerConnection and add Builder::with_cluster_{identity,reload,client_auth}

## Goal

Allow a `moq-relay` embedder to read each live (and handover predecessor) outbound cluster peer connection's verified TLS leaf and certificate-chain identity on `PeerConnection`, and configure cluster listener TLS via `Builder::with_cluster_{identity,reload,client_auth}` (matching `with_listen_{identity,reload,client_auth}`: in-memory self-signed `tls::Identity`, explicit `tls::ReloadTrigger` grouping for file-backed cert/root reloads without OS file watchers, and fail-closed `tls::ClientAuth::Roots { roots, require: true }`).

Non-goals: adding inbound accepted connections to `PeerState::connections` / `PeerConnection` (inbound admission already receives `moq_auth::Peer` with verified leaf + chain fingerprints via `rs/moq-relay/src/auth.rs:1596`, and `PeerConnection` represents configured outbound cluster sessions); changing `/nodes` HTTP JSON output by default; weakening cluster mTLS verification or allowing unverified cluster peers; pulling this ahead of `0.23.0` into `0.22.x`.

## Plan

Decided 2027-01-02 (afk, /quest-afk): land as a strictly additive `0.23.x` API in `rs/moq-relay` (with any minimal `rs/moq-tokio` plumbing needed) - `#15089` already addressed live leaf fingerprint pinning/revocation, so adding verified chain/CA visibility on outbound `PeerConnection`s and in-memory cluster TLS hooks cleanly in `0.23.x` avoids delaying `0.23.0` while removing disk-watcher and pin-history heuristics for embedders (alternatives: pull ahead of `0.23.0` into `0.22.x` like `#15089`, or close).

### Verified baseline on `main`

- `rs/moq-relay/src/nodes.rs:160-200,304`: `PeerState` (`"One configured outbound peer"`) holds `connections: Vec<PeerConnection>` (`"A live outbound cluster session"`), which currently exposes `{ id, transport }` (no verified TLS leaf/chain identity) and tracks active + handover predecessor outbound peer connections.
- `rs/moq-tokio/src/connection.rs:716,758,1049`: connection lifecycle `Phase` and negotiated `PeerIdentity` plumbing.
- `rs/moq-relay/src/auth.rs:1596`: `auth::peer(identity: &moq_tokio::tls::PeerIdentity) -> Option<moq_auth::Peer>` already maps verified leaf + chain fingerprints for inbound admission.
- `rs/moq-relay/src/cluster/listen.rs:104,160`: cluster listener validation (`check()`) and TLS setup (`cluster.listen.{cert,key,root}`).
- `rs/moq-relay/src/config.rs:503-516`: copies the public listener's `tls.cert`/`tls.key` into `cluster.listen.{cert,key}` when unset (`:503-506`), and refuses `tls::ClientAuth::Any { .. }` when an external auth source is configured on the public listener (`:513-516`).
- `rs/moq-crypto/src/tls/mod.rs:939`: `tls::ClientAuth` policy enum (including `None`, `Any { require }`, and CA-verifying policies).
- `rs/moq-relay/src/builder.rs:80-95,313,398`: `Builder` already exposes `with_listen_{identity,reload,client_auth}` and `with_connect_{identity,reload}` (with conflict checks against file-based CLI flags at `:80-95`), plus `with_cluster_provider`, but lacks `with_cluster_{identity,reload,client_auth}`.

### Implementation steps

1. **Verified TLS leaf/chain identity on outbound `PeerConnection`:**
   - Expose the negotiated, verified TLS peer identity (leaf SHA-256 fingerprint and verified certificate chain fingerprints, reusing `moq_auth::Peer` or a compact verified-identity type mirroring `auth::peer` at `rs/moq-relay/src/auth.rs:1596`) on `PeerConnection` (`rs/moq-relay/src/nodes.rs:194`) for **both** live outbound connections and handover predecessor links (`nodes.rs:304`).
   - Keep `/nodes` JSON output unchanged by default (e.g. `#[serde(skip)]` or opt-in field/accessor so existing `/nodes` consumers see no schema surprise).
   - Ensure the identity reflects the actual TLS session negotiated on that outbound connection (never inferred from current pin configuration) so retired-CA or overlapping-leaf revocation decisions are exact.
2. **Programmatic cluster TLS hooks on `Builder`:**
   - Add `Builder::with_cluster_identity`, `Builder::with_cluster_reload`, and `Builder::with_cluster_client_auth` in `rs/moq-relay/src/builder.rs`, matching the types, ergonomics, and semantics of `with_listen_{identity,reload,client_auth}` (`tls::Identity`, `tls::ReloadTrigger`, and `tls::ClientAuth`) and wiring them cleanly through `rs/moq-relay/src/cluster/listen.rs`.
   - **Fail-closed config validation (`builder.rs:80-95`, `config.rs:503-516`, `cluster/listen.rs:104`):**
     - Run the conflict check between `with_cluster_{identity,reload,client_auth}` and file-based cluster flags (`cluster.listen.{cert,key,root}`) **before** public-listener certificate inheritance (`rs/moq-relay/src/config.rs:503-506`), and skip inheriting `tls.{cert,key}` into `cluster.listen` whenever `with_cluster_identity` is set (so a relay using PEM files for its public listener and `with_cluster_identity` for its cluster mesh starts cleanly, while explicitly setting both `cluster.listen.{cert,key}` and `with_cluster_identity` is refused).
     - Fail closed if `with_cluster_client_auth` passes any `tls::ClientAuth` policy that admits unverified clients: refuse `ClientAuth::None`, any optional policy (`require: false`), **and `ClientAuth::Any { .. }` regardless of `require`** (since `ClientAuth::Any { require: true }` accepts arbitrary self-signed certificates with no CA chain verification; mirror the guard pattern at `rs/moq-relay/src/config.rs:513-516`), leaving only `ClientAuth::Roots { roots, require: true }` (with non-empty file-backed PEM roots).
     - Verify `cluster::Listen::check()` accepts `with_cluster_identity` (without `cluster.listen.{cert,key}` PEM files) and `with_cluster_client_auth(ClientAuth::Roots { roots, require: true })` (without `cluster.listen.root`).
3. **Verification & negative controls:**
   - Add integration tests in `rs/moq-relay` covering:
     - Outbound peer connections (including during active handover with both live and predecessor links present) expose exact verified leaf and intermediate/root CA chain fingerprints on `PeerConnection`; rotating to a new CA/leaf immediately distinguishes old-CA connections from new-CA connections.
     - `/nodes` HTTP JSON response stays unchanged by default.
     - Cluster relay starting with `with_cluster_{identity,reload,client_auth}` (using `tls::Identity` for the listener cert, `ClientAuth::Roots { roots, require: true }` for file-backed CA verification, and `ReloadTrigger::reload()` to explicitly reload updated root/cert PEM files without OS file watchers, plus a mixed relay serving its public listener from PEM files alongside `with_cluster_identity`) accepts valid mTLS peers and rejects revoked CAs/leaves after reload.
     - Negative controls failing closed on: explicit `cluster.listen.{cert,key,root}` combined with `with_cluster_{identity,client_auth}`, `ClientAuth::None`, optional (`require: false`) client auth, and `ClientAuth::Any { require: true }`.
   - Run `just api-diff --deny --changed=origin/main`, `just rs fast moq-relay`, `just rs fast moq-tokio`, and `just ci`.

Public API: additive (`PeerConnection` verified TLS leaf/chain identity accessor/field in `rs/moq-relay`; `Builder::with_cluster_{identity,reload,client_auth}`). Wire: none.

## Closes

- [#15267](https://github.com/moq-dev/moq/issues/15267)
