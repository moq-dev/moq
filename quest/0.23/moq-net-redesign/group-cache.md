# [M] Implement sharded GroupCache and FetchCoalescer with 1x backbone deduplication in Rattle

## Goal

Implement the historical cache and upstream fetch deduplication layer in native Rattle as small, single-owner, `#![never_panics]`, `#![total]`, memory-bounded sans-IO crates (`rattle/group_cache` ~800 LOC + `rattle/fetch_coalesce` ~500 LOC, over `rattle/slab_store`, `rattle/rangemap`, `rattle/kio`, and `rattle/moq_coding`):

- **`rattle/group_cache`:** Per-shard immutable LRU holding `first_frame == 0` groups (both `Complete` groups and dropped/aborted `Incomplete` `bare FIN` groups under normal budget/`max_age`, never treating `Incomplete` as a proven `GROUP_END` boundary), explicit `Skipped(key, prev)` links, and `track_end` (NEVER storing `Hole::Old` or advisory `SUBSCRIBE_DROP`), with exact shard-local `Bill`/`Unbilled` byte accounting, runtime `resize(target)` with immediate eviction, non-stranding `poll_charged` wakeups and `used`/`charged`/`capacity` gauges for `moq-relay`'s memory governor, lazy `Publisher Max Age` enforcement, a 5-line provable `lookup_time` / `lookup_key` / `lookup_oldest` resolver via `Prev` chains, and zero-overhead `capacity == 0` pass-through.
- **`rattle/fetch_coalesce`:** Per-track single-flight and sub-span-clipping upstream `FETCH` coalescer + unified `FetchHandler` pull cursor abstraction (replacing all 5 `_archive` hooks on `TrackState`), guaranteeing **1x backbone bandwidth** across concurrent relative (`LiveBack(D)`) and absolute (`Time(t)`) fetches even when `capacity == 0`.

Non-goals: live forwarding rings (owned by [live-track.md](/quest/0.23/moq-net-redesign/live-track.md)), route selection or `TrackBridge` failover (owned by [route-node.md](/quest/0.23/moq-net-redesign/route-node.md) and [track-bridge-and-reader.md](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md)), wire codecs, or `rs/moq-net` cutover.

## Plan

Runs in Wave 2 in parallel with [live-track.md](/quest/0.23/moq-net-redesign/live-track.md) and [route-node.md](/quest/0.23/moq-net-redesign/route-node.md). Directly eliminates Bug Classes 1–3 (`Misses` 47 fields / 4,059 LOC, `Hole::Old`, `capacity = 0` hangs/spins, `eviction.departed` ghost maps, and global `cache::Pool` lock contention from deleted `cache-pool-sharding.md`).

- **`rattle/group_cache` (sharded immutable group LRU + relay memory-governor control):**
  - **Admission invariant (distinguishing local `Declared` vs upstream/local `Truncated` incomplete groups):** `insert_group` accepts `first_frame == 0` groups fitting within the shard/entry budget in three states:
    1. `Complete { end_ts: Option<u64> }`: full group ended by `GROUP_END` / `GROUP_END_AT`.
    2. `Incomplete::Declared`: reserved strictly for an authoritative local source (local writer `Drop`/`abort()` or local `FetchHandler` returning incomplete). Committed frames stay cached under normal shard budget/`max_age` and answer `lookup_key(k)` as `Hit(Incomplete::Declared)`, satisfying `group-finish-end.md` and `moq-archive` replay tests.
    3. `Incomplete::Truncated`: EVERY incomplete group received from an upstream session (bare `FIN` on live stream or `FETCH_GROUP` End Tag 0, on both `moq-lite-08` and `moq-lite-07`) as well as any group locally cut short while receiving (upstream crash, mid-group failover drop, or stream reset/expiry). Held as a fallback only: `lookup_key(k)` returns `MissWithFallback(held_frames)` whenever an upstream route or `FetchHandler` can answer so every relay hop asks upstream for a complete copy and upgrades the cache atomically to `Complete` (or, if upstream returns another `Incomplete` copy `0..m`, serves that upstream answer and replaces the held `Truncated` copy when `m > k`), serving the held `0..k` frames only if no upstream is reachable or the upstream fetch fails!
    Front-shed open groups (`first_frame > 0`), cold-relay failover slots (`first_frame > 0`), and advisory drops (`SUBSCRIBE_DROP`) are rejected at the type boundary and NEVER enter the cache. Neither `Incomplete::Declared` nor `Incomplete::Truncated` ever acts as a proven `GROUP_END` boundary for `lookup_time` / `Prev` pause resolution.
  - **Stored entry fields:** Keyed by `key: u64`, holding `prev: Prev`, `state: Complete { end_ts } | Incomplete(Declared | Truncated)`, `aged_from: Option<Instant>` (when its `Publisher Max Age` window starts: for a live-ingested group, when the first later group arrived, `None` until one does; for a `FETCH`-filled entry, when it was fetched), `live_arrived_at: Option<Instant>` (`Some(t)` only for live-ingested `LiveTrack` groups, `None` for `FETCH`-filled entries), frames (with optional `inflated_size: Option<u32>` on `Deflate` tracks and optional `ext` via `SliceRef`), explicit `Skipped { key, prev }` links, and `track_end: Option<TrackEnd>`.
  - **Exact shard-local byte accounting, runtime `resize`, `poll_charged` wakeups, and gauges:**
    - Each shard owns its own LRU list and byte budget (`used <= shard_cap`, modeled with linear `Bill`/`Unbilled` accounting tokens so zero bytes can leak or double-bill on eviction, upgrade, expiry, or track removal; sharding by `(Identity, track)` hash removes cross-core pool contention).
    - Expose **`resize(total_target: u64)`** to rebalance per-shard caps dynamically under memory pressure and **immediately evict** stalest entries down to the new target (supporting `rs/moq-relay/src/cache.rs:338-385`'s default headroom `governor()`).
    - Track monotonic **`charged() -> u64`** across shards and provide non-stranding **`poll_charged(waiter, next)`** wakeup (linear wake ticket / clear-then-recheck so `governor()` wakes reliably whenever `charged >= next` or when the pool drops).
    - Expose **`used() -> u64`**, **`capacity() -> u64`**, and hit/miss/eviction counters feeding `moq_relay_cache_*` gauges.
  - **Lazy `Publisher Max Age` (exempting the latest group per `drafts/draft-lcurley-moq-lite.md` `#expiration`):** On read, if `track.max_age` is set and the entry is **not** the track's latest group (`key < largest_known_key`), treat as expired/evict lazily once `now - entry.aged_from > max_age` (so `max_age = 0 ms` retains the latest group and serves local hits rather than expiring it on first read, and a live group that stayed latest longer than `max_age` still gets its whole window once a later one arrives), without maintaining global expiry timer queues. The arrival of a later live group stamps `aged_from` on the previous latest entry, and a live group stored after a later one arrived takes that arrival time. Memory pressure MAY evict any entry sooner.
  - **`capacity == 0` pure pass-through:** When `shard_cap == 0`, `insert_group` is a pure no-op and `lookup_*` returns `Miss` cleanly with zero spin or special-case state.
  - **5-line provable local resolution (`AGENTS.md` cache contract):**
    - `lookup_time(t)`: find `A = max(k <= t)` and `B = min(k > t)`:
      1. `A` is a live (unexpired) `Complete` group with `A.end_ts > Some(t)` -> **Proven Hit `A`**.
      2. `B` links continuously back to `A` via `Prev::Group` (directly or across stored `Skipped` links) and `A` is `Complete`:
         - If `A.end_ts == Some(e)` with `e <= t` -> **Proven Pause -> Hit `B`** (or `Ended` if `B == track_end`).
         - If `A` is `Complete` with `A.end_ts == None` (snapshot/catalog, fixing `#12885`) -> **Proven Hit `A`**.
      3. No `A` exists, `t < first.key`, and `first.prev == Prev::First` -> **Proven Hit `first`**.
      4. Anything else (`Incomplete` `A`, `Prev::Unknown`, missing neighbor, expired entry, or `capacity == 0`) -> **Miss** (caller MUST ask upstream and wait; NEVER invent content, skips, or ends).
    - `lookup_oldest()` hits locally iff the smallest held entry has `prev == Prev::First` (or `track_end` proves empty track); `lookup_key(k)` returns `Hit(Complete)` or `Hit(Incomplete::Declared)` when held, `MissWithFallback(Truncated)` when stored as `Incomplete::Truncated` (so callers fetch upstream while reachable and fall back to held frames only if upstream cannot answer), `Skipped` when proven skipped or strictly inside a proven `(prev_key, next_key)` gap, and `Miss` otherwise.
- **`rattle/fetch_coalesce` (1x backbone deduplication + unified `FetchHandler`):**
  - **Cache-first span clipping:** Every incoming `FETCH(start..end)` resolves `Complete` and `Incomplete::Declared` spans from `GroupCache` first (0x backbone). Uncovered miss sub-spans and `Incomplete::Truncated` keys (while an upstream route or `FetchHandler` is reachable) flow to `FetchCoalescer`.
  - **Warm relative-to-absolute normalization (converting `LiveBack(D ms)` to `Track.timescale` units):** When the track has a known `live_ts` / `live_key` on a warm relay:
    - On timed tracks (`timescale > 0`), convert `D` milliseconds into track timestamp ticks (`ticks = ceil_div(D * timescale, 1000)` using `u128` overflow-safe math) and normalize `Start::LiveBack(D)` to concrete `Time(live_ts.saturating_sub(ticks))..BeforeKey(live_key)` so concurrent `Start::Live { max_delay: 8s }` and `Start::Time(T - 8s)` viewers share the same upstream `FETCH` span (e.g., at 90 kHz, `8000 ms` = `720_000` ticks, never raw `8000`).
    - On scale-less tracks (`timescale == 0`), stamp an optional `live_arrived_at: Option<Instant>` ONLY on live-ingested `LiveTrack` groups (groups filled by `FETCH` carry `None` so historical backfills never look freshly arrived). Resolve `Start::LiveBack(D)` locally ONLY when the cache holds a continuous `Prev`-linked live chain reaching back to a predecessor with `live_arrived_at < now.saturating_sub(D)` (or `Prev::First`); otherwise return `Miss` and coalesce concurrent `LiveBack` misses onto a single widest `LiveBack(max_D)` upstream `FETCH` (satisfying `AGENTS.md`'s proven-boundary invariant).
  - **Single-flight, partial-overlap clipping, and shared priority aggregation:** Maintain a bounded table (e.g., max 16 per track) of active in-flight upstream `FETCH` spans:
    - Subsumed requests attach as waiters to the existing in-flight fetch (sharing streamed groups as they arrive, even at `capacity == 0` so 500 concurrent cold misses trigger **1** upstream `FETCH`).
    - Partially overlapping requests attach to the overlapping in-flight span and emit an upstream `FETCH` ONLY for the uncovered sub-span.
    - Cold thunder-herd `LiveBack(D)` requests (before `live_ts` is known) coalesce onto a single widest `LiveBack(max_D)` request.
    - **Shared priority aggregation:** Each active upstream `FETCH` uses the **highest priority (`max`) among its currently attached waiters**, recomputed whenever a waiter joins, calls `update(priority)`, or leaves/cancels, emitting `FETCH_UPDATE { Priority }` upstream whenever the aggregate max changes (so one viewer lowering its priority never slows a higher-priority sibling sharing the same backfill).
    - Waiter settlement uses linear `Owed` wake tickets so every attached waiter receives completion/error even when racing `track_end`, cancellation, or upstream failure.
  - **Unified `FetchHandler` interface:** Define one clean pull-cursor interface shared by relay upstreams, `moq-archive`, and `moq-transcode`, eliminating all 5 `_archive` methods from `moq-net` (`expire_at`, `store_group`, `store_through`, `FillGroups::frame_end`, `accept_bounded`).
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across both crates.
  - Prove `GroupCache` admission invariant (`first_frame == 0` only; `Incomplete::Declared` vs `Incomplete::Truncated` distinction where `Truncated` never hides an upstream copy while a route can answer and neither `Incomplete` variant counts as a proven `GROUP_END` witness), exact shard byte conservation (`Bill`/`Unbilled`, `used <= shard_cap` including immediately after `resize(target)`), non-stranding `poll_charged` linear wake discharge (including on pool drop), `lookup_time` / `lookup_key` / `lookup_oldest` soundness (never returns a hit without a proven `Prev` / `Complete` `end_ts` witness; never invents skips or ends), `capacity == 0` liveness, and `FetchCoalescer` bounded in-flight table + `max`-waiter priority aggregation + linear `Owed` waiter discharge on every outcome.
- **Verification & MIR upload:**
  - Bounded Rattle interpreter cases + translated Rust tests (debug, release, ASan, Miri) covering all historical `Prev` gap, snapshot (`#12885`), `Incomplete::Declared` hit vs `Incomplete::Truncated` upstream-miss-and-upgrade (plus fallback when upstream is gone), shared-`FETCH` max-priority aggregation when a waiter updates/leaves, runtime `resize(target)` immediate eviction + `poll_charged` governor wakeup + gauges, `Publisher Max Age`, `capacity = 0`, cold thunder-herd `LiveBack`, and mixed relative+absolute coalescing cases + `klaw` concurrent-waiter/eviction/resize/cancel checks.
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Graduate reusable Rattle data-plane and routing crates into moq](/quest/0.23/moq-net-redesign/graduate-rattle-deps.md) - provides `rattle/slab_store`, `rattle/rangemap`, and `rattle/moq_coding`

## Related

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - integrates `GroupCache` and `FetchCoalescer` with `TrackBridge` and `TrackReader`
- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - `_archive` hooks are replaced by public `FetchHandler`

## Hosts

- linux - proving `rattle/group_cache` and `rattle/fetch_coalesce` with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
