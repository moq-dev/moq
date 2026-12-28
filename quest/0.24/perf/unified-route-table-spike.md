# [XL] Spike: consolidate OriginState and kixel-net route tables into one interned store

## Goal

Implement and evaluate as a spike (running in `0.24` after `0.23`'s [moq-wire-crate](/quest/0.23/moq-wire-crate.md) split lands) collapsing `moq-net`'s `OriginState::RouteTable`, `OwnClaims` bridge, and `kixel_net::route::Router` into **one** canonical `kixel_net::route::Node` backed by dense interned `u32` slab IDs for `(Path, Identity, NodeName, Session)`, lock-free read snapshots (RCU/immutable prefix trie views), and a wire-edge adapter for legacy hop-chain peers (`moq-lite-01..06`, preserving 100% of published wire versions and `lite06_churn` semantics per `AGENTS.md`). After implementation, evaluate measured before/after control-plane RAM, route-churn CPU (`routes`, `session_announce`, `session_join_*`, `relay_sim`), and code complexity to decide whether deleting `OriginState::RouteTable` and `OwnClaims` is a clear net improvement worth landing.

Non-goals: dropping or breaking any published wire version or legacy hop-chain routing semantics (per `AGENTS.md` and [moq-wire-crate](/quest/0.23/moq-wire-crate.md)); landing without a post-implementation keep/drop evaluation; changing `moq-net` public origin APIs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ spike consolidating both route engines into a single canonical interned `kixel-net::route::Node` with a legacy hop-chain wire-edge adapter in `0.24` (after `moq-wire-crate` completes the `0.23` split keeping `origin::RouteTable` intact during that split), evaluating measured RAM, churn CPU, and complexity before landing or deleting `OriginState::RouteTable` (rejected: bypassing `OwnClaims` on `lite-07+` only while keeping `OriginState::RouteTable` permanently alongside; dropping legacy hop-chain peers; landing without spike evaluation).

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ dropped standalone `quest/0.23/route-wakes.md` (which targeted the separate `OriginState` / `kixel-net` front wake index) and folded single-write targeted-front wake elimination into this unified interned store spike so the index is designed once on the consolidated route table.

### Traced baseline

- Every relay currently mirrors announcements across **two globally-locked monolithic route engines** bridged by a third mutex:
  1. `OriginState` (`rs/moq-net/src/model/origin/state.rs`, behind `kio::Shared<SendCell<OriginState>>`) holds `RouteTable` (`rs/moq-net/src/model/origin/table.rs`) where each prefix `Entries` maintains **7 maps/sets** (`by_id`, `ranked`, `own_ranked`, `identities`, `senders`, `hops`, `vias`). Every route mutation calls `routes.cursors_touching(prefix)`, allocating and sorting a fresh `Vec<ConsumerId>` under the global lock.
  2. `OwnClaims` (`rs/moq-net/src/model/origin/announce.rs`, behind `std::sync::Mutex`) attaches **three** full-origin cursors (`routes`, `downstream`, `here`) plus 4 maps (`best`, `unmarked`, `entered`, `gone`) solely to replicate route diffs into `kixel_net::route::Node`.
  3. `kixel_net::route::Node` (`rs/kixel-net/src/route/node.rs:260-292`, behind a global `Mutex<State>`) wraps `Router` (`rs/kixel-net/src/route/relay.rs:1313-1405`), which stores **~28 separate `BTreeMap`/`BTreeSet` indexes** cloning `Path`, `Broadcast`, `Identity`, and `NodeName` keys across pointer-heavy B-tree nodes.

### Spike scope & evaluation

1. **Interned slab handles in `kixel-net::route`**: Intern `Path`, `Identity`, `NodeName`, and session keys into dense `u32` slab IDs (refcounted or epoch-reclaimed on removal) so internal routing tables store compact integers and flat `Vec`/sparse-set indexes instead of cloning `Path`/`Identity` across ~28 B-trees.
2. **One canonical store + lock-free read views**: Point `moq-net`'s `Origin` directly at `kixel_net::route::Node`, evaluating deletion of `OwnClaims` and `OriginState::RouteTable`. Expose read-only prefix/route snapshots via RCU/Arc-swap (or sharded read locks) so viewer joins, `/announced` reads, and `follow` lookups do not serialize against route mutations. Replace `cursors_touching`'s per-mutation `Vec` alloc + sort with an intrusive subscriber/watcher index.
3. **Legacy hop-chain wire-edge adapter**: Translate `moq-lite-01..06` hop-chain announcements and split-horizon exclusions at the legacy wire boundary into the canonical `Node` (only paying hop-chain bookkeeping when legacy peers are attached), preserving full wire compatibility and `lite06_churn` correctness.
4. **Measure & decide (keep/drop verdict)**:
   - Compare before/after on `rs/moq-net/benches/routes.rs`, `session_announce`, `session_join_*`, `relay_endpoints::web_announced`, and `relay_sim` (`cluster_failover`, `join_ramp`), recording both CPU and `retained_bytes` / RSS at 10k-100k broadcasts.
   - Verify full `kixel-net` route search tests, `lite06_churn`, `moq-net` suite, `just test interop --all`, and `klaw` routing/failover models.
   - Report net LOC deleted/added, memory reduction, and churn speedup; land only if it is a clear net win.

Public API: none. Wire: none.

## Related

- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - runs earlier in `0.23` keeping `origin::RouteTable` intact during the crate split; this `0.24` spike evaluates superseding it with one interned `kixel-net::route::Node` plus legacy adapter
- [Spike: writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - complementary data-plane fast path
