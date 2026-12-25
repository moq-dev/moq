# [S] Make group::Consumer::keep_alive and refresh_if_stale lock-free

## Goal

Eliminate `GroupState` `std::sync::Mutex` acquisitions on every egress frame and
prefetch tick in `moq-net` (`group::Consumer::keep_alive` and
`Cursor::refresh_if_stale`), so hot-broadcast fan-out stays on `kio::Log`'s
lock-free read path while preserving exact idle-expiry restarts and cache
`access_sum` accounting.

Non-goals: replacing `kio::Channel` / `WaiterList` live-edge waking (owned by
[SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) and
[kio-wait-token-spike](/quest/0.24/kio-wait-token-spike.md)); sharding
`cache::Pool` counters (owned by
[cache-pool-sharding](/quest/0.24/perf/cache-pool-sharding.md)); changing
public API or wire protocols.

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ make
`group::Consumer::keep_alive` and `Cursor::refresh_if_stale` lock-free via
`cache::Access` so egress frame pops never lock `GroupState`'s `std::sync::Mutex`
(rejected: leaving per-frame mutex locking until `0.24`'s SPMC rewrite).

### Traced baseline

- `rs/moq-net/src/lite/publisher/serve_group.rs:659` calls
  `self.group.keep_alive()` on every frame popped from a subscriber's batch (and
  similarly at `rs/moq-net/src/lite/publisher/subscribe.rs:553`,
  `rs/moq-net/src/ietf/publisher/payload.rs:669`, and
  `rs/moq-net/src/ietf/publisher/advertise.rs:2000,2023`).
- `rs/moq-net/src/model/group/consumer.rs:916-918` implements `keep_alive()` as
  `self.cursor.state.read().charge.refresh()`, taking `Channel::value`'s
  exclusive `std::sync::Mutex` (`rs/kio/src/channel.rs:42-44`) on every frame
  for every viewer, completely bypassing `Cursor`'s lock-free `kio::Log`
  prefetch (`rs/moq-net/src/model/group/cursor.rs:282-312`).
- `Cursor::refresh_if_stale()` (`rs/moq-net/src/model/group/cursor.rs:115-122`)
  also takes `self.state.read().charge.refresh()` once per coarse tick per
  reader.
- `Charge::touch()` (`rs/moq-net/src/model/cache.rs:3297-3306`) only touches
  `self.access` (already an `Arc<Access>` shared on `cursor.alive.access`),
  `self.track` (immutable while attached), `self.counted` (a boolean), and
  `track.pool.access_refresh(prev, target)` when `target > prev`.

### Approach

1. **Pack the `counted` bit into `cache::Access::stamp`**
   (`rs/moq-net/src/model/cache.rs:2996-3043`):
   - Reserve bit 63 (`COUNTED`) of `Access::stamp` (the shifted tick + boost
     fits well under 63 bits) so `Access` itself knows atomically whether the
     group is still in the evictable population.
   - Mask and preserve bit 63 at every existing `Access::stamp` call site in
     `rs/moq-net/src/model/cache.rs`:
     - `Access::get()` (`cache.rs:3009`, used by `Charge::accessed()` at
       `cache.rs:3135`, eviction walks, and pool mean updates) must return
       `self.stamp.load(Ordering::Relaxed) & STAMP_MASK` so bit 63 never skews
       eviction order or `access_sum`.
     - `Access::bump(target)` (`cache.rs:3033`, used by `Charge::touch()` on
       writes at `cache.rs:3303`) must replace raw `fetch_max` with a CAS loop
       comparing `(cur & STAMP_MASK) >= target` and preserving `cur & COUNTED`
       while writing `(cur & COUNTED) | target`, returning `cur & STAMP_MASK`
       (and whether `COUNTED` was set).
   - Guard `Access::touch()` with a relaxed load (`if self.expires.load(Relaxed) != u64::MAX`)
     before storing `u64::MAX` so repeated frames within one tick keep the
     cache line in shared-read state instead of dirtying it on every frame.
   - Add a lock-free `Access::refresh(&self, pool: &Pool)` method that calls
     `self.touch()`, computes `target = pool.stamp(READ_BOOST)`, returns
     immediately on a relaxed load when `(cur & STAMP_MASK) >= target`, and
     otherwise runs the same bit-preserving CAS loop; only if `COUNTED` was set
     on the winning CAS does it call `pool.access_refresh(old_stamp, target)`.
   - When `Charge` enters or leaves the evictable population (`count`/`uncount`/
     `clear`), atomically set or clear `COUNTED` on `Access::stamp` via RMW and
     reconcile `pool.access_sum` using the exact masked stamp observed in that
     RMW so concurrent lock-free `Access::refresh()` calls can never drift
     `access_sum` or `access_count`.
2. **Route `keep_alive()` and `refresh_if_stale()` through `cursor.alive.access`**:
   - Update `group::Consumer::keep_alive()` (`consumer.rs:916`) and
     `Cursor::refresh_if_stale()` (`cursor.rs:115`) to call
     `self.cursor.alive.access.refresh(self.cursor.cache.pool())` with zero
     `GroupState` lock acquisitions.
   - Keep `keep_alive()` clearing `expires` (via `Access::touch()`) even within
     the same sampled tick so slow batch drains still restart idle expiry.
3. **Verify**:
   - Prove zero `access_sum` / `access_count` drift under concurrent
     `Access::refresh()` + `Charge` population transitions (`count`/`uncount`/
     `clear`) with a `klaw` model or Loom/stress test, alongside existing
     `keep_alive_restarts_expiry_within_one_sampled_tick` and
     `keep_alive_keeps_the_counted_access_mean_balanced` tests in
     `rs/moq-net/src/model/group/test.rs:1653-1685`.
   - Measure before/after lock contention and instructions/frame on `fanout`
     (`just bench-profile lock` and `just bench-profile instructions`) and run
     `just check`.

Public API: none. Wire: none.

## Related

- [Spike: writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - eliminates remaining `TrackState` / `WaiterList` contention in `0.24`
- [Shard cache::Pool accounting and track registry across cores](/quest/0.24/perf/cache-pool-sharding.md) - removes cross-core `cache::Pool` atomic contention
