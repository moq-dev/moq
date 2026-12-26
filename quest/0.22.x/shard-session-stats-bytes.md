# [S] Release outer sessions lock during stats snapshots and adaptively shard SessionCounters::bytes

## Goal

Eliminate connect, retag, and disconnect stalls behind periodic
`Registry::report()` and `Registry::snapshot()` walks in `moq-net::stats`
(`rs/moq-net/src/stats.rs`) when tens of thousands of sessions share a
`(tier, label)` row, without bloating RAM for relays serving thousands of tiny
1-2 session labels.

Non-goals: changing `moq-net::stats` public API, Prometheus/stats wire schema,
or `moq-relay::session::Registry` (owned by
[relay-idle-connection-ram](/quest/0.24/perf/relay-idle-connection-ram.md)).

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ stop holding
the outer `shared.sessions` lock across `counters.snapshot(now)` walks and
adaptively shard `SessionCounters::bytes` once a row grows hot so connect,
retag, disconnect, and periodic readouts scale concurrently without inflating
per-label memory on small rows.

### Traced baseline

- `rs/moq-net/src/stats.rs:1576,1631,1704`: `Registry::snapshot_at()` (`:1631`)
  and `Registry::report()` (`:1704`) hold the outer `shared.sessions` lock
  across every `counters.snapshot(now)` walk, while every new connect and retag
  acquires that same outer `shared.sessions` lock in `session_counters()`
  (`:1576`). Sharding `SessionCounters::bytes` alone would still leave every
  connect and retag blocked for the full 100k-entry report walk.
- `rs/moq-net/src/stats.rs:424,502-605`: each `(tier, label)` `SessionCounters`
  row holds a single `bytes: Mutex<SessionBytes>` containing `folded: Payload`
  and `live: HashMap<usize, Arrival>` for every live session in that row.
  Allocating a fixed 64-shard cache-padded array (~8 KiB) upfront for every
  row would waste ~80 MB on relays with 10,000 tiny 1-2 session labels.

### Approach

1. **Release `shared.sessions` before walking per-row `SessionCounters`**:
   - In `Registry::snapshot_at()` (`stats.rs:1631-1642`), clone the
     `(Tier, Arc<SessionCounters>)` list under `shared.sessions.lock()`, drop
     the outer lock, and run `counters.snapshot(now)` outside it.
   - In `Registry::report()` (`stats.rs:1704-1725`), snapshot the
     `(Tier, Path, Path, Arc<SessionCounters>)` entries under
     `shared.sessions.lock()`, drop the outer lock while calling
     `counters.snapshot(now)`, and re-acquire `shared.sessions.lock()` only
     for rows that looked empty to prune them if `Arc::strong_count` is now
     back to 1 (re-verifying `unheld && empty` with the `Acquire` fence under
     the lock so a session joining between the two lock acquisitions is never
     pruned or double-counted).
2. **Adaptively shard `SessionCounters::bytes` on hot rows**:
   - Keep small `(tier, root, label)` rows compact (e.g., a single
     `Mutex<SessionBytes>` or `Small`/`Sharded` state behind an `OnceLock` /
     `RwLock`-free pointer or small-to-sharded upgrade, or a modest shard count
     allocated lazily only once a row's live session count crosses a threshold
     such as 64-128 sessions).
   - Once sharded, route `join` and `leave` to `shards[hash(Arc::as_ptr(traffic)) & mask]`
     and let `SessionCounters::snapshot(now)` visit shards one lock at a time,
     preserving per-session `folded + live` monotonicity across leave and retag
     transitions.
3. **Verify**:
   - Run all existing `moq-net::stats` unit tests (monotonicity, retag,
     activity window, and empty-row pruning) and add concurrent stress tests
     exercising simultaneous `session()`/`retag()`/`drop()` + `report()` /
     `snapshot()` across threads to verify non-decreasing totals, exact final
     counts, and zero lost/prematurely pruned rows on racing joins.
   - Measure both:
     - Multi-threaded connect/retag/disconnect + periodic `report()` throughput
       on a hot shared tier (`rs/moq-net/benches/stats.rs`).
     - Retained heap across 10,000 small labels (1-2 sessions each) to confirm
       no per-label shard-array RAM regression.
   - Run `quest gate cargo test -p moq-net`.

Public API: none. Wire: none.

## Related

- [Measure and cut relay per-connection idle RAM](/quest/0.24/perf/relay-idle-connection-ram.md) - compacts and shards `moq-relay::session::Registry`
