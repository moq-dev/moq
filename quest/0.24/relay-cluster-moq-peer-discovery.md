# [M] Replace moq-relay 30 s cluster HTTP polling and cache with MoQ peer discovery

## Goal

Replace `moq-relay`'s 30 s HTTP peer-list polling loop (`rs/moq-relay/src/cluster/sources.rs:18-23, 155-178`) and its 720-line custom RFC HTTP cache (`rs/moq-relay/src/http_client.rs`) with live MoQ JSON-track peer-list subscription (retaining OS file watching for local file paths), deleting `rs/moq-relay/src/http_client.rs` and removing the `sh/rs/interval.allow:7` polling exemption so cluster discovery obeys `AGENTS.md` ("Learn broadcast-live and peer-status changes through MoQ tracks, announcements, or session-auth verdicts, never polling or timer loops; add what MoQ lacks") and `VISION.md`.

Non-goals: removing LAN mDNS discovery (`--cluster-lan`) or local file-watched peer lists; changing `kixel-net` routing protocols; shipping a breaking CLI/config removal before `0.24` (`version.json` `phase = "breaking"` in `0.24`).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ eliminate `moq-relay`'s 30 s HTTP polling loop and 720-line `CachedClient` in `0.24` by replacing HTTP `--cluster-api-url` polling with live MoQ peer-list track subscription while preserving local file watching.

### Verified baseline

- `rs/moq-relay/src/cluster/sources.rs:18-23, 155-178`: polls `--cluster-api-url` every `CONNECT_API_POLL_INTERVAL = Duration::from_secs(30)` via `kio::clock::interval(...)`.
- `sh/rs/interval.allow:7`: explicitly exempts `rs/moq-relay/src/cluster/sources.rs` from the mechanical no-interval lint (`"polls the operator's HTTP connect API for the peer list, which MoQ does not carry"`).
- `rs/moq-relay/src/http_client.rs:1-720`: 720 lines of custom RFC HTTP cache (`Cache-Control`, `ETag`, `Last-Modified`, `Mutex<Option<...>>`) built solely to absorb the 30 s poll load.

### Approach

1. **Live MoQ peer-list track subscription**:
   - Define a minimal, documented MoQ JSON track schema (using `moq-json`, same peer-list structure already parsed by `parse_api_peer_list` in `rs/moq-relay/src/cluster/dial.rs`) so a cluster control-plane publisher pushes peer-list updates immediately over a MoQ track subscription (`moq://` / `https://` WebTransport MoQ endpoint) with zero polling latency and zero HTTP cache machinery.
   - Retain local file-path watching (`moq_tokio::watch::Files`) for file-based operators (Kubernetes ConfigMaps / mounted secrets / local dev).
2. **Delete HTTP polling & `http_client.rs`**:
   - Remove the `http(s)` polling branch in `rs/moq-relay/src/cluster/sources.rs`, delete `rs/moq-relay/src/http_client.rs` (720 LOC) and its `reqwest` cluster-API cache plumbing, remove `--cluster-api-root` if unused (or map cleanly to MoQ TLS roots), and remove the `rs/moq-relay/src/cluster/sources.rs` line from `sh/rs/interval.allow`.
   - Document the `0.24` migration from HTTP `--cluster-api-url` polling to MoQ peer-list tracks in `rs/moq-relay/MIGRATE.md` and `doc/bin/relay/`.
3. **Verify**: Add deterministic integration tests verifying instant peer addition, update, and removal over a live MoQ JSON track (and reconnect/resubscribe on control-plane restart) plus local file-watch updates, verify `sh/rs/scan.py` passes without the `interval.allow` exemption, and run `just rs fast moq-relay` and `just ci`.

Public API: breaking CLI/config change in `0.24` (replaces HTTP polling on `--cluster-api-url` / `[cluster.api]` with MoQ track peer discovery while preserving local file watching). Wire: none (uses existing MoQ + `moq-json` tracks).

## Related

- [Graduate relay handoff, cluster peer discovery, and drain state machines into native Rattle](/quest/0.24/rattle-relay-and-client-cores/relay-handoff-and-cluster.md) - sibling `moq-relay` cluster state-machine work
