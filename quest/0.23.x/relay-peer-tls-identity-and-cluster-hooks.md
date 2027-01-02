# [M] Expose verified peer TLS chain identity on PeerConnection and add Builder::with_cluster_{identity,reload,client_auth}

## Goal

Allow a `moq-relay` embedder to read each live (and handover predecessor) peer connection's verified TLS leaf and certificate-chain identity on `PeerConnection`, and supply or reload cluster TLS identity and fail-closed client auth directly from memory via `Builder::with_cluster_{identity,reload,client_auth}`.

Non-goals: changing `/nodes` HTTP JSON output by default (keep `/nodes` serialization backward-compatible unless explicitly opted in); weakening cluster mTLS verification or allowing unverified cluster peers; pulling this ahead of `0.23.0` into `0.22.x`.

## Plan

Decided 2027-01-02 (afk, /quest-afk): land as a strictly additive `0.23.x` API in `rs/moq-relay` (with any minimal `rs/moq-tokio` plumbing needed) - `#15089` already addressed live leaf fingerprint pinning/revocation, so adding verified chain/CA visibility and in-memory cluster TLS hooks cleanly in `0.23.x` avoids delaying `0.23.0` while removing disk-watcher and pin-history heuristics for embedders (alternatives: pull ahead of `0.23.0` into `0.22.x` like `#15089`, or close).

### Verified baseline on `main`

- `rs/moq-relay/src/nodes.rs:194,304`: `PeerConnection` currently exposes `{ id, transport }` (no verified TLS leaf/chain identity) and tracks active + handover predecessor peer connections.
- `rs/moq-tokio/src/connection.rs:716,758,1049`: connection lifecycle `Phase` and negotiated `PeerIdentity` plumbing.
- `rs/moq-relay/src/auth.rs:1596`: `auth::peer(identity: &moq_tokio::tls::PeerIdentity) -> Option<moq_auth::Peer>` already maps verified leaf + chain fingerprints for inbound admission.
- `rs/moq-relay/src/cluster/listen.rs:104,160`: cluster listener validation (`check()`) and TLS setup.
- `rs/moq-crypto/src/tls/mod.rs:939`: `tls::ClientAuth` policy enum.
- `rs/moq-relay/src/builder.rs:80-95,313,398`: `Builder` already exposes `with_listen_{identity,reload,client_auth}` and `with_connect_{identity,reload}` (with conflict checks against file-based CLI flags at `:80-95`), plus `with_cluster_provider`, but lacks `with_cluster_{identity,reload,client_auth}`.

### Implementation steps

1. **Verified TLS leaf/chain identity on `PeerConnection`:**
   - Expose the negotiated, verified TLS peer identity (leaf SHA-256 fingerprint and verified certificate chain fingerprints, reusing `moq_auth::Peer` or a compact verified-identity type mirroring `auth::peer` at `rs/moq-relay/src/auth.rs:1596`) on `PeerConnection` (`rs/moq-relay/src/nodes.rs:194`) for **both** live connections and handover predecessor links (`nodes.rs:304`), covering both inbound accepted and outbound dialed cluster/peer links.
   - Keep `/nodes` JSON output unchanged by default (e.g. `#[serde(skip)]` or opt-in field/accessor so existing `/nodes` consumers see no schema surprise).
   - Ensure the identity reflects the actual TLS session negotiated on that connection (never inferred from current pin configuration) so retired-CA or overlapping-leaf revocation decisions are exact.
2. **In-memory cluster TLS hooks on `Builder`:**
   - Add `Builder::with_cluster_identity`, `Builder::with_cluster_reload`, and `Builder::with_cluster_client_auth` in `rs/moq-relay/src/builder.rs`, matching the ergonomics and semantics of `with_listen_{identity,reload,client_auth}` and wiring them cleanly through `rs/moq-relay/src/cluster/listen.rs`.
   - **Fail-closed config validation (`builder.rs:80-95`, `cluster/listen.rs:104`):**
     - Refuse combining in-memory hooks (`with_cluster_identity`, `with_cluster_reload`, `with_cluster_client_auth`) with conflicting file-based cluster TLS options (`cluster.tls.{cert,key,root}` / file reload flags) with clear errors.
     - Fail closed if `with_cluster_client_auth` passes any `tls::ClientAuth` policy that admits unverified clients (such as `ClientAuth::None` or optional client auth): cluster mTLS must always require a verified peer certificate chain.
     - Verify `cluster::Listen::check()` accepts an in-memory cluster identity/client-auth configuration with zero PEM files on disk.
3. **Verification & negative controls:**
   - Add integration tests in `rs/moq-relay` covering:
     - Outbound and inbound peer connections (including during active handover with both live and predecessor links present) expose exact verified leaf and intermediate/root CA chain fingerprints on `PeerConnection`; rotating to a new CA/leaf immediately distinguishes old-CA connections from new-CA connections.
     - `/nodes` HTTP JSON response stays unchanged by default.
     - Cluster relay starting with `with_cluster_{identity,reload,client_auth}` and zero on-disk PEM files accepts valid mTLS peers, reloads certs/roots from memory to reject revoked CAs/leaves, and refuses conflicting file + in-memory options as well as unverified `ClientAuth::None` / optional policies (negative controls failing closed).
   - Run `just api-diff --deny --changed=origin/main`, `just rs fast moq-relay`, `just rs fast moq-tokio`, and `just ci`.

Public API: additive (`PeerConnection` verified TLS leaf/chain identity accessor/field in `rs/moq-relay`; `Builder::with_cluster_{identity,reload,client_auth}`). Wire: none.

## Closes

- [#15267](https://github.com/moq-dev/moq/issues/15267)
