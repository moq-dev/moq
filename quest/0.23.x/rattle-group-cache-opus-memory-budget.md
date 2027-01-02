# [M] Measure and bound Rattle GroupCache resident and billed memory for 60 s Opus retention

## Goal

Measure and bound resident (`VmRSS`) and billed memory overhead for 200 tracks × 60 s of 80-byte Opus audio (240 kB raw payload/track) on Rattle `GroupCache` to `< 3×` payload at 20 ms groups (1 frame/group) and `< 2×` payload at 100 ms groups (5 frames/group), without artificially lowering peer-bound structural charges.

Non-goals: patching deleted legacy `rs/moq-net/src/model/cache.rs` (where 20 ms groups measured 29.5× payload and 100 ms groups measured 8.3× payload); gaming the budget by lowering `ENTRY_BYTES` / `FRAME_BYTES` / `PIECE_BYTES` or `FRAME_COST` / `PIECE_COST` below real per-entry overhead; changing public APIs or wire formats.

## Plan

Decided 2027-01-02 (afk, /quest-afk): target a `0.23.x` Rattle `GroupCache` memory measurement and optimization quest after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) deletes the legacy cache, aiming for `< 3×` payload at 20 ms groups and `< 2×` payload at 100 ms groups - avoids throwaway legacy tuning while bounding voice-agent retention memory near physical limits without weakening hostile-peer billing (alternatives: tighter `< 2×`/`< 1.5×` budget, or close).

### Verified baseline on `main`

- Legacy `moq-net::cache::Pool` measurements from [#15249](https://github.com/moq-dev/moq/issues/15249) (200 tracks × 3,000 × 80 B Opus frames = 240 kB raw payload/track): 100 ms groups = `2.00 MB` `VmRSS` (`8.3×`, `1.69 MB` billed); 20 ms groups = `7.09 MB` `VmRSS` (`29.5×`, `6.10 MB` billed).
- `rs/moq-net/benches/backing.rs`: existing backing-store benchmark surface to extend with the 200-track × 60 s × 80 B Opus benchmark (20 ms and 100 ms groups, measuring `VmRSS`, `GroupCache::used()` / `charged()`, per-group overhead, per-frame overhead, slab pinning/fragmentation, and post-teardown RSS).
- `rattle/group_cache/src/group.rt:7,10,13`: `ENTRY_BYTES = 256`, `FRAME_BYTES = 64`, `PIECE_BYTES = 16`.
- `rattle/live_track/src/frame.rt:12,16`: `FRAME_COST = 128`, `PIECE_COST = 16`.

### Implementation steps

1. **Measure first on Rattle `GroupCache` (`rs/moq-net/benches/backing.rs`):**
   - Implement the reproducible 200-track × 60 s × 80 B Opus retention benchmark (20 ms / 1-frame groups and 100 ms / 5-frame groups, with `finish_at` on each group) on the Rattle-backed `rs/moq-net` engine.
   - Break down the measured delta `VmRSS` and billed bytes across: per-group map/metadata overhead, per-frame metadata overhead, `StreamSlab` utilization / pinning / fragmentation across tracks, and teardown reclamation (verifying RSS and slab occupancy drop back to baseline once tracks close or expire).
2. **Optimize real storage overhead only where measurements justify it:**
   - **Invariant (no billing games):** Never lower `ENTRY_BYTES` / `FRAME_BYTES` / `PIECE_BYTES` (`rattle/group_cache/src/group.rt:7,10,13`) or `FRAME_COST` / `PIECE_COST` (`rattle/live_track/src/frame.rt:12,16`) unless actual measured physical bytes per entry/frame/piece strictly drop below the updated constant; billed bytes must remain a truthful upper bound so hostile peers cannot store tiny groups/frames for free (`AGENTS.md`).
   - If measurements exceed `< 3×` payload (20 ms) or `< 2×` payload (100 ms), optimize the true dominant physical cost (for example: compacting small completed groups/frames into packed slab/arena segments, shrinking `Entry` / `Group` / `Frame` metadata layouts, or eliminating slab fragmentation/pinning across concurrent audio tracks), keeping only measured wins and updating Rattle proofs accordingly.
   - If Rattle `GroupCache` already beats `< 3×` / `< 2×` on `VmRSS` and billed overhead out of the box after `cutover-rs.md`, keep the benchmark and regression budget assertion without speculative packing machinery.
3. **Verification:**
   - Record before/after `VmRSS` and billed-byte tables for both 20 ms and 100 ms groups in PR `## Validation`, confirming `< 3×` payload (`< 720 kB`/track) at 20 ms and `< 2×` payload (`< 480 kB`/track) at 100 ms, plus full reclamation on close/eviction.
   - Add a deterministic regression check (and negative control verifying hostile tiny-group/empty-frame billing still hits `cap` truthfully without OOM).
   - If Rattle `.rt` files change: run `snek prove --write`, `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`. Run `just rs fast moq-net` and `just ci`.

Public API: none. Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - replaces legacy `model/cache.rs` with Rattle `GroupCache`

## Closes

- [#15249](https://github.com/moq-dev/moq/issues/15249)

## Related

- [Add bounded consumer pins and sliding live-range pins to Rattle group_cache and moq-relay](/quest/0.23.x/rattle-cache-consumer-pins.md) - also modifies `rattle/group_cache` `Entry` and `Budget` layouts

## Hosts

- linux - `VmRSS` measurements from `/proc/self/status` and `snek prove --check` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
