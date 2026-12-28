# [M] Implement unified interned RouteNode, ScopeView, and HealthMonitor sidecar in Rattle

## Goal

Eliminate `0.22`'s split-brain routing (`OriginState::RouteTable` vs `kixel-net` `route::Node` synced by a 3-cursor `OwnClaims` loop) and tangled `Standby`/`Rival`/`JudgeTask` machinery by implementing two cleanly isolated native Rattle crates (`rattle/route_node` split into `<= ~1,000`-LOC modules/crates over `rattle/kixel_{route,relay,node}` + `rattle/health_monitor` ~500 LOC):

- **`rattle/route_node`:** One interned route store (dense `u32` IDs for `Path`, `Identity`, `NodeId`, `SessionId`) backed by proven `kixel_route`/`kixel_relay`/`kixel_node`, exposing a **single `decide(path, identity, exclude) -> Ready(Route) | Waiting(Reason) | Unavailable`** authority driving BOTH announce export AND request forwarding (linear `Waiting` wake tickets prove zero stranding), dynamic monotonic `ScopeView` (powering `origin::Scope` / `origin::View`), and lock-free read snapshots for viewer joins and listings.
- **`rattle/health_monitor`:** Optional sidecar strictly outside `LiveTrack`, `GroupCache`, and `TrackBridge` that monitors payload-only progress on multi-route paths, probes alternate routes via `Mode::Timing` timestamps, and talks to `RouteNode` solely via `penalize(route_id, ttl)`.

Non-goals: modifying `rattle/kixel_{route,relay,node}` to depend on `moq_*` (preserve strict acyclic layering), implementing wire codecs, or migrating `rs/moq-relay` auth wiring (stays in [origin-scope/session.md](/quest/0.23/origin-scope/session.md)).

## Plan

Runs in Wave 2 in parallel with [live-track.md](/quest/0.23/moq-net-redesign/live-track.md) and [group-cache.md](/quest/0.23/moq-net-redesign/group-cache.md). Directly absorbs deleted `quest/0.24/perf/unified-route-table-spike.md` and `quest/0.24/route-forward-states.md` into `0.23`.

- **Unified interned `RouteNode` (`rattle/route_node`, splitting sub-crates such as `rattle/route_intern` / `rattle/scope_view` if approaching ~1,000 LOC each):**
  - **Dense `u32` interning:** Intern `Path`, `Identity`, `NodeId`, and `SessionId` once at ingress/egress boundaries with bounded refcounted intern tables so hot-path route lookups, rankings, announce diffs, and split-horizon exclusions operate on `u32` indices instead of heap-allocated strings and clones.
  - **Single `decide()` authority (advertise == forward, closing `#9231` / deleted `route-forward-states.md`):**
    - One function `decide(path_id, identity_id, exclude_session) -> Decision::{Ready(route_id), Waiting(reason), Unavailable}` computes both what `RouteNode` exports on `ANNOUNCE` / `ROUTE` streams and what `TrackBridge` / `FetchCoalescer` forwards requests to.
    - Track pending waiters via linear `Waiting` wake tickets so every route transition (`Ready`, `Unavailable`, session close, drain, penalty expiry, or scope revocation) discharges affected waiters with zero stranding.
    - Enforce `<= 32`-hop loop-free chains (backing `kixel-00` `SUBSCRIBE_PATH` / `FETCH_PATH` / `DATAGRAMS_PATH` to permanently kill 3-relay loop `#13406`).
  - **Dynamic monotonic `ScopeView` (backing `origin::Scope`, `origin::View`, `RouteMeta`, and `#12557`):**
    - Support static `Prefixes` (zero watch cost) and dynamic revocable `Scope` handles (`set`, `revoke`, drop -> `Unauthorized`) composed monotonically with `root`, exact matches, exclusions, hidden-path filtering, and mounts.
    - Narrowing/revocation monotonically retracts announcements/routes and notifies every handed-out `Broadcast` / `Track` / `Fetch` permit; widening re-announces withheld paths without ever resurrecting a terminally revoked handle.
    - Expose immutable/read-mostly snapshot views for fast viewer lookups and `/announced` listings without blocking writers.
- **Isolated optional `HealthMonitor` sidecar (`rattle/health_monitor`):**
  - Not instantiated on single-connection clients (zero overhead outside multi-route relays/clients).
  - Observes **payload-only** progress events from `TrackBridge` on active multi-route tracks (timing updates alone never reset the stall budget, so a hung encoder always fails over).
  - Compares alternate routes strictly **by timestamp** (via `Mode::Timing` probes; never frame index, so 30 fps vs 60 fps rungs compare accurately).
  - Until a track delivers its first frame, doubles the initial stall budget (default 2s, capped) after each move so slow-starting encoders are not thrashed forever.
  - Only effect on routing is calling `route_node.penalize(route_id, ttl)` (bounded exponential backoff TTL), with zero shared mutable state with `LiveTrack`, `GroupCache`, or `TrackBridge`.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across all crates.
  - Prove **advertise == forward equivalence** (`decide()` consistency), loop-free `<= 32`-hop invariant, intern table refcount / memory bounds, monotonic `ScopeView` intersection and terminal non-resurrection, linear `Waiting` wake discharge, and `HealthMonitor` bounded probes + payload-only progress + exponential backoff cap.
- **Verification & MIR upload:**
  - Bounded Rattle interpreter cases + translated Rust tests (debug, release, ASan, Miri) + `klaw` liveness checks for `decide()` forward/advertise convergence, multi-hop drain/re-route, dynamic scope narrow/widen/revoke races, and `HealthMonitor` cold-rung / hung-encoder / 30fps-vs-60fps scenarios.
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Graduate reusable Rattle data-plane and routing crates into moq](/quest/0.23/moq-net-redesign/graduate-rattle-deps.md) - provides `rattle/kixel_{route,relay,node}` and `rattle/moq_coding`

## Related

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - uses `RouteNode::decide()` and feeds payload progress to `HealthMonitor`
- [Dynamic origin scoping and broadcast ownership](/quest/0.23/origin-scope/README.md) - exposes `ScopeView` through `moq-net` / `@moq/net` public `origin::Scope` and `origin::View`

## Hosts

- linux - proving `rattle/route_node` and `rattle/health_monitor` with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
