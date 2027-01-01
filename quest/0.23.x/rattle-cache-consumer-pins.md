# [M] Add bounded consumer pins and sliding live-range pins to Rattle group_cache and moq-relay

## Goal

Add proven bounded consumer pins (supporting both bounded key ranges and sliding/live open-ended ranges that automatically attach to newly inserted/arriving groups up to `cache.pins`), the relay origin-track recent-history floor (`with_floor` / `FLOOR`), and an exhaustion refusal counter (`moq_relay_cache_pin_refused_total`) across `rattle/group_cache`, `rattle/moq_host`, `rs/moq-net`, and `rs/moq-relay` (restoring `cache.pins` config, `moq_relay_cache_pinned_bytes` gauge, and both halves of `rs/moq-relay/tests/integration/cache_pins.rs` on the Rattle cache).

Non-goals: wiring `rs/moq-hls` or `rs/moq-archive` onto pins (handled next in [hls-and-archive-cache-pins.md](/quest/0.23.x/hls-and-archive-cache-pins.md)); breaking `0.23.0` public APIs or wire versions (`0.23.x` is additive); patching deleted legacy `rs/moq-net/src/model/cache.rs`.

## Plan

Decided 2027-01-01 (maintainer, [#15151](https://github.com/moq-dev/moq/issues/15151)):

- ✅ Plan Rattle-backed consumer pins and HLS/archive wiring as two `[M]` additive quests in `0.23.x` after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) deletes legacy `rs/moq-net/src/model/cache.rs` (rejected: holding `0.23.0` cutover for pins; wiring HLS/archive against deleted legacy `0.22.x` `model/cache.rs`).
- ✅ Provide a sliding/live range pin (`pin_from` / open-ended live range covering newly arriving groups up to `cache.pins`) alongside bounded range pins, so consumers blocked on backpressure or I/O need no concurrent arrival-watcher task (rejected: snapshot-only `pin(range)` covering only already-cached groups).

### Steps

1. **Bounded & sliding consumer pins and origin floor in `rattle/group_cache` (`Shard`, `Entry`, `Budget`, `GroupCache`):**
   - Extend `Shard` (`rattle/group_cache/src/shard.rt:146-163,242-271,349-426`), `Entry` (`rattle/group_cache/src/entries.rt:24-36`), `Budget` (`rattle/group_cache/src/budget.rt:34-105`), and `GroupCache` (`rattle/group_cache/src/cache.rt:58-171`) with live-attaching consumer pin leases and an optional per-track recent-history floor:
     - **Bounded key ranges** (`[lo, hi]`) and **sliding/live open-ended ranges** (`pin_from(floor)` covering `[floor, ∞)` with explicit `advance(new_floor)`): both pin any already-held matching groups *and* automatically attach to newly inserted/arriving groups whose key falls inside the active range (up to the finite pin budget). This ensures both consumers blocked on I/O or backpressure (`moq-archive`) and header-only segmenters whose payload is fetched on demand (`moq-hls` `Reader::Headers`) protect matching groups as soon as they enter the cache without needing concurrent arrival-watcher tasks or re-pinning hooks.
     - **Bounded origin-track recent-history floor (`with_floor`):** Support keeping the recent `floor` duration (5 s `FLOOR` in `rs/moq-relay/src/cache.rs:36,173`) behind the live edge of relay-originated tracks protected from pressure eviction *only within a finite byte budget*: bill floor bytes against the publishing session's `limits.client.live_edges` (`rs/moq-relay/src/limits.rs:66-78`, 256 MiB default) and a finite node-wide floor cap in `Governor` (preserving the origin floor measured in `test/mixed-cache/README.md:119-120` and billed in `moq_relay_cache_pinned_bytes` without allowing peer-controlled unbounded memory per `AGENTS.md`). Past that budget (or on tracks with no floor budget), floor entries lose protection first and downgrade to ordinary evictable entries reclaimed by `stalest`/`make_room`/`resize`.
   - **Budget, admission (`insert`/`store`), eviction, & resize invariants:**
     - Split or extend `Budget` (`rattle/group_cache/src/budget.rt:37`, currently enforcing single `used <= cap`) so evictable bytes stay bounded by `cap` (`evictable <= cap`), consumer-pinned bytes stay strictly bounded by `pin_cap` (`pinned <= pin_cap`), and protected floor bytes stay strictly bounded by `floor_cap` (`floor_used <= floor_cap`), allowing bounded overshoot past `cap` without breaking exact linear byte billing.
     - Update `Shard::insert` (`shard.rt:265`, which currently rejects `cost > self.budget.cap()`) and `Shard::store` (`shard.rt:366`, `make_room(cap - cost)`), and refine `Shard::insert`'s proven `through` postcondition (`shard.rt:256`, scoping `cap == 0 -> false` to insertions not admitted by an active consumer pin or within-budget floor), so a group covered by an active pin range or within-budget floor is admitted directly against `pin_cap` / `floor_cap` even when `cap == 0` or `cost > cap` (e.g. after `pool.resize(0)` or a governor shrink). Once `floor_cap` is full, excess floor groups are NOT admitted past `cap` and lose floor protection.
     - `Shard::stalest`, `Shard::make_room`, and `Shard::resize` never evict entries held by an active consumer pin lease or within-budget floor; shrinking capacity below currently protected bytes evicts all evictable entries (including any floor entries downgraded past `floor_cap`) cleanly without panicking.
   - **Idle-expiry survival while pinned:** Actively pinned entries survive wall-clock idle expiry (`cache.duration`) while held (bounded strictly by `cache.pins`), eliminating legacy `cache.duration`'s 30 s idle-expiry surprise on >30 s HLS playlist windows or archive backpressure stalls while preserving track `Publisher Max Age` honesty where declared.
   - **Non-blocking exhaustion refusal:** Never block when `cache.pins` is spent. A bounded pin that exceeds remaining pin budget returns `None` cleanly, and a newly inserted group matching an active pin range that would exceed `cache.pins` stays unpinned cleanly (falling back to normal evictable admission if `cap` allows); both increment a monotonic `pin_refused` counter in `Counts` / `Totals` (`rattle/group_cache/src/shard.rt:40-48`, `cache.rt:66-76`).
   - **Explicit terminal paths (`AGENTS.md`):** Dropping/releasing a pin handle, advancing a sliding pin's floor, closing a track (`Shard::close_track`, `shard.rt:176-184`), or closing the shard (`Shard::close`, `shard.rt:156-163`) immediately decrements pinned bytes, prunes retired leases, and releases `StreamSlab` slices across cancel, close, and reorder with zero leaks. In particular, update `Shard::close` to drain *all* remaining entries directly (including pinned entries) rather than draining through `stalest()`, which skips pinned entries.
2. **Node-wide pin and floor budgets in `rattle/moq_host` (`Governor`, `Track`):**
   - Extend `Usage`, `Parts`, and `Governor` (`rattle/moq_host/src/governor.rt:19-35,49-314`) and `Track` (`rattle/moq_host/src/track.rt:251,2805-2838`) with node-wide finite consumer-pin budget accounting (`pin_budget`, `pinned`, `pin_refused`) and finite floor budget accounting (`floor_budget` / per-session `live_edges` limit, `floor_used`) so the sum of consumer-pinned bytes never exceeds `cache.pins` and the sum of protected floor bytes never exceeds the session/node floor budget.
   - Ensure `Governor::resize` / `Parts::weigh` respects each track's within-budget pinned and floor bytes when rebalancing shares, downgrades floor entries past budget to evictable, and `Track::ungovern` / `Governor::leave` / `Governor::close` immediately returns pinned and floor budget on teardown.
3. **Additive `rs/moq-net` API & `rs/moq-relay` config/metrics/tests:**
   - Expose additive Rattle-backed pin handles and floor configuration on `rs/moq-net` (`track::Consumer` live-attaching bounded range pin and sliding/live range pin handle with `advance(floor)` + `Drop` release, plus `cache::Config::{with_pins, with_floor}`, `Pool::pinned()`, and `Pool::pin_refused()`).
   - Restore `cache.pins` config (finite budget defaulting to `"1%"`, refusing `"none"`) and `FLOOR` (5 s origin-track floor, bounded by `limits.client.live_edges` and the node-wide floor budget) wiring in `rs/moq-relay/src/cache.rs`, restore `moq_relay_cache_pinned_bytes` gauge and add `moq_relay_cache_pin_refused_total` counter in `rs/moq-relay/src/internal/metrics.rs` (updating `rs/moq-relay/src/internal/metrics/tests.rs`).
   - Restore both halves of `rs/moq-relay/tests/integration/cache_pins.rs` (`pins_and_the_floor_serve_a_subscriber_after_pressure`) against the Rattle cache covering bounded range pins, sliding/live range pins (including groups arriving *after* `pool.resize(0)`), the 5 s origin-track floor within budget, a high-bitrate / multi-track client exceeding its floor budget (`limits.client.live_edges` / `floor_cap`) confirming excess floor groups lose protection and evict under pressure, idle-expiry survival past 30 s while pinned, non-blocking budget exhaustion incrementing `moq_relay_cache_pin_refused_total`, and immediate pinned-byte release on handle drop, floor advance, track close, and session teardown.
4. **Proofs, negative controls, & verification:**
   - Update `rattle/group_cache/specs/` (`Shards.antt`, `History.antt`) and `rattle/moq_host` MIR proofs plus deterministic `kio`/`klaw` tests proving:
     - `evictable <= cap`, `pinned <= pin_cap`, and `floor_used <= floor_cap` across single-track and multi-track shards and governor rebalances, including `Shard::insert` admission against `pin_cap` / `floor_cap` when `cap == 0` and refusal/downgrade past budget.
     - `stalest`/`make_room`/`resize` never evict a consumer-pinned entry or within-budget floor entry, always evict unpinned and over-budget floor entries down to `cap`, and bound total unevictable bytes by `pin_cap + floor_cap`.
     - Exact linear pinned-byte conservation (`pinned == 0` and `floor_used == 0`, with all `StreamSlab` slices released once all pins drop, advance past held groups, tracks close, or `Shard::close` runs).
     - Negative controls that fail when the pinned-entry eviction guard, `cap == 0` pin-admission path, `pin_cap` or `floor_cap` bound, `Shard::close` pinned drain, or drop/close release accounting is removed.
   - Update `rattle/README.md` if new proven invariants are added.
   - Run `snek prove --write` + `snek upload` (for affected packaged crates), `snek prove --check`, `snek upload --check`, `just api-diff --deny --changed=origin/main`, `just rattle`, `just rattle-rust`, and `just test rs` (including `cache_pins`).

Public API: additive (`rs/moq-net` live-attaching bounded and sliding/live pin handles, `cache::Config::{with_pins, with_floor}`, `Pool::{pinned, pin_refused}`; `rs/moq-relay` `cache.pins` config, 5 s origin floor wiring, `moq_relay_cache_pinned_bytes` gauge, and `moq_relay_cache_pin_refused_total` counter). Wire: none.

## Role

- advice - Rattle MIR specifications and proofs for bounded and sliding consumer pins in `group_cache` and `moq_host`

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - deletes legacy `model/cache.rs` pins for `0.23.0`; this quest restores pins additively on Rattle `GroupCache`
- [Pin listed HLS segments and unread archive groups in the relay cache](/quest/0.23.x/hls-and-archive-cache-pins.md) - wires `moq-hls` and `moq-archive` onto these pins and closes [#15151](https://github.com/moq-dev/moq/issues/15151)

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
