# [M] Split top Rust merge-conflict source monoliths (kuic connection, moq-relay cluster, moq-hls export)

## Goal

Decompose the three hottest non-test Rust source merge-conflict magnets (`rs/kuic/src/connection/mod.rs`, `rs/moq-relay/src/cluster.rs`, and `rs/moq-hls/src/export/mod.rs`) into cohesive sibling submodules so parallel Rust PRs stop colliding in single files, with zero public API, wire, or runtime behavior changes.

Non-goals: changing QUIC, cluster routing, or HLS semantics; splitting `moq-net`'s wire engines (owned by `/quest/0.23/moq-wire-crate.md`); introducing new crates or public types.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ include Rust monolith splits in full decoupling scope (rejected: skipping Rust splits; build/tooling only).

Current sizes on `origin/main`: `rs/kuic/src/connection/mod.rs` (~279 KB), `rs/moq-relay/src/cluster.rs` (~159 KB), and `rs/moq-hls/src/export/mod.rs` (~46 KB).

Implementation:

1. **Split `rs/kuic/src/connection/mod.rs` into cohesive private submodules under `rs/kuic/src/connection/`**:
   - Extract coherent `impl Connection` blocks and private helpers by responsibility (e.g., packet receive/decrypt/frame dispatch, transmit/pacing/probe scheduling, handshake/crypto/key-update, path/migration/CID management, timers/close/drain) while keeping `Connection`'s struct definition, `pub` API, and `sh/rs/frame-drop.sh` proof target intact.
   - Keep module boundaries clean and obvious so future upstream quinn syncs (`/quest/0.24/vendor-sync/quinn.md`) stay straightforward to map.
2. **Split `rs/moq-relay/src/cluster.rs` -> `rs/moq-relay/src/cluster/`**:
   - Decompose into cohesive sibling modules under `rs/moq-relay/src/cluster/mod.rs` (e.g., configuration/types, peer/node lifecycle, route/announce sync, health/failover, metrics/tests) with `pub` re-exports unchanged.
3. **Split `rs/moq-hls/src/export/mod.rs` into cohesive submodules under `rs/moq-hls/src/export/`**:
   - Separate playlist/variant rendering, segment writing/timing, and live windowing/cleanup into focused sibling modules with `pub` exports unchanged.
4. **Verify**:
   - Confirm `sh/api-diff` reports zero public API changes across `kuic`, `moq-relay`, and `moq-hls`, verify `sh/rs/frame-drop.sh` still passes, and run `just ci`.

Public API: none. Wire: none.

## Related

- [Split moq-wire crate out of moq-net](/quest/0.23/moq-wire-crate.md) - splits `moq-net` wire engines in `0.23`
- [Sync kuic with upstream quinn](/quest/0.24/vendor-sync/quinn.md) - future upstream quinn sync against `rs/kuic/src/connection/`
