# [M] Shard cache::Pool accounting and track registry across cores

## Goal

Eliminate cross-core cache-line bouncing and global track-lock serialization in `moq-net`'s `cache::Pool` (`rs/moq-net/src/model/cache.rs`) so multi-publisher relay ingest scales linearly across 32-64 worker cores, while preserving `cache::Pool`'s public API, `moq_relay_cache_*` gauge accuracy, and exact `PoolWeak::poll_charged` wakeup semantics required by unit tests and [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371) (`moq.pro` `relay-memory-pressure`).

Non-goals: changing cache eviction policies, pin semantics, or `cache::Pool`'s public API; replacing `moq-relay`'s memory governor (tracked in [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ shard `cache::Pool`'s hot counters and track registry and inline per-group `Access`/`Footprint` state, superseding the older 2026-10-08 note in `quest/0.24/perf/README.md` (which only measured single-publisher `#5031`) with new multi-publisher contention measurements.

### Measured & traced baseline (2026-12-25, 64-core aarch64 `azure-arm`)

- `swole bench` on `rs/moq-net/benches/contended.rs::track_parallel_write` (independent tracks sharing only one `cache::Pool`):
  - 1 writer: `3.112 us` wall (`3.118 us` user + `98 ns` sys = `3.216 us` CPU/write)
  - 2 writers: `1.789 us` wall (`3.457 us` user + `157 ns` sys = `3.614 us` CPU/write; `1.74x` speedup)
  - 4 writers: `977.9 ns` wall (`3.795 us` user + `182 ns` sys = `3.977 us` CPU/write; `3.18x` speedup)
  - 8 writers: `616.5 ns` wall (`4.445 us` user + `328 ns` sys = `4.773 us` CPU/write; **+48% CPU/write**, only `5.05x` speedup on 8 cores)
- Traced hotspots in `rs/moq-net/src/model/cache.rs`:
  - `Pool::Inner` (`cache.rs:212-270`) packs `used`, `charged`, `charge_wake`, `capacity`, `pinned`, `pins`, `floating`, `fill_held`, `recorded`, `tick`, `access_sum`, and `access_count` contiguously without cache-line padding.
  - Every chunk/frame write (`Charge::add` at `cache.rs:3043-3058` -> `Pool::add` at `cache.rs:860-868`) executes `used.fetch_add(Relaxed)` + **`charged.fetch_add(SeqCst)`** + **`charge_wake.load(SeqCst)`** + `Footprint::add` -> `pinned.fetch_add` on those shared cache lines across every worker core.
  - Every group open (`Track::charge` at `cache.rs:2240-2260`) allocates 2 separate `Arc`s (`Access` and `Footprint`).
  - `Pool::tracks: kio::Lock<BTreeMap<Id, Weak<Track>>>` (`cache.rs:248, 839-848`) serializes every track attach/drop relay-wide, and `Pool::reclaim` (`cache.rs:547`) clones every `Arc<Track>` and acquires every track's lock globally.

### Approach

1. **Padded per-shard counters**: Shard hot write-side counters (`used`, `charged`, `pinned`, `pins`, `floating`, `fill_held`, `recorded`, `access_sum`, `access_count`) into a cache-line-aligned (`#[repr(align(128))]` for aarch64/x86_64) array indexed by a cheap thread/track shard id (e.g., thread-local shard slot or track-id hash). Hot writes touch only their local shard with `Relaxed` atomics; cold readers (`Pool::used`, metrics scrapes, `reclaim`) sum across shards, preserving exact byte accounting for unit tests and `moq_relay_cache_*` gauges.
2. **Exact, non-stranding `poll_charged` wakeup without global cross-core contention**: Never use a fixed per-shard stride that could miss a summed threshold across evenly-loaded shards, and never rely on plain `Relaxed` ordering across separate shard counter and alarm words (on aarch64, a writer could miss a newly armed alarm while the waiter misses the new charge and strands). Instead, when `poll_charged(waiter, target)` arms a waiter, compute `rem = target.saturating_sub(sum_charged())` and assign each shard a local alarm at `shard_charged + (rem / num_shards).max(1)` (pigeonhole bound: at least one shard crosses its local alarm at or before the global sum reaches `target`), using either a per-shard `SeqCst` handshake on that shard's own uncontended cache line or an atomic RMW on the same word the charge updates, then re-summing after arming. When a shard hits its local alarm, it re-sums all shards: if `sum >= target`, it wakes the waiters; otherwise it halves/re-arms the remaining per-shard budgets. With no waiter armed (`u64::MAX`), writes touch zero shared wake cache lines across cores. Model-check the arm/charge/wake handshake with `klaw` alongside `rs/moq-net/src/model/cache/test.rs:681-689` and `governor_samples_on_each_step_of_growth` to prove zero stranding.
3. **Shard `Pool::tracks`**: Replace the single `kio::Lock<BTreeMap<Id, Weak<Track>>>` with sharded locks (or per-shard maps), so track open/close does not serialize across unrelated rooms/workers, and let `reclaim`/`sweep` walk shards incrementally without cloning every track `Arc` upfront when early shards already clear the excess.
4. **Inline `Access` and `Footprint`**: Embed `Access` and `Footprint` inside the group's existing state allocation (or one shared allocation) instead of two extra `Arc::new` calls per group open.
5. **Measure before/after**: Re-run `swole bench` on `rs/moq-net/benches/contended.rs::track_parallel_write` (extending/checking up to 16-32 writers on multi-core Linux), plus a multi-publisher `just bench-relay` workload and `just check`.

Public API: none. Wire: none.

## Related

- [Spike: writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - removes per-track reader contention; this removes the remaining global write-side `cache::Pool` bottleneck
- [#10371](https://github.com/moq-dev/moq/issues/10371) - relay memory governor relying on `poll_charged` and `moq_relay_cache_*` gauges
