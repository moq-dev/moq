# [M] Implement lock-free SPMC LiveTrack, LiveDatagrams, and Timing track in Rattle

## Goal

Implement the live-forwarding data plane in native Rattle as small, single-owner, `#![never_panics]`, `#![total]`, memory-bounded sans-IO crates (`rattle/live_track` ~1.2–1.4k LOC + `rattle/live_datagrams` ~400 LOC, over `rattle/slab_store`, `rattle/kio`, and `rattle/moq_coding`):

- **`rattle/live_track`:** SPMC ring buffer holding the active live tail of a track (unique `key: u64` accepting out-of-order late lower keys within the live window + acyclic `prev: Prev`, bounded per-group live sliding window defaulting to `32 MiB` with `first_frame` front drop so long-lived single-group streams never hit a hard cap, single-frame cap `32 MiB`, per-track `Compression` passthrough, optional opaque `ext: Option<SliceRef>`, per-reader local `max_delay` using arrival timestamps stored directly on ring slots, and linear `Owed` wake tickets).
- **`rattle/live_datagrams`:** Bounded SPMC datagram ring (`key`/`ts`, payload `SliceRef`, per-reader local `max_delay`, coalesced wakes, zero per-reader shared mutation).
- **Companion `Mode::Timing` track support:** Independent timing-only group/frame-timestamp ring (zero frame sizes) so lazy encoders and transcoders emit source frame timestamps without waking payload caches or poisoning payload tracks.

Non-goals: historical group caching or `FETCH` coalescing (owned by [group-cache.md](/quest/0.23/moq-net-redesign/group-cache.md)), route failover (owned by [track-bridge-and-reader.md](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md)), wire codecs, or `rs/moq-net` cutover.

## Plan

Runs in Wave 2 in parallel with [group-cache.md](/quest/0.23/moq-net-redesign/group-cache.md) and [route-node.md](/quest/0.23/moq-net-redesign/route-node.md), reusing the lock-free SPMC ring and per-worker wake patterns proven in `kixel-ai/rattle2`'s `rattle/fanout` and `rattle/worker` benchmarks (`~348-417` instr/msg/reader).

- **Core `LiveTrack` invariants and state (`rattle/live_track`):**
  - **Live tail with bounded out-of-order group admission:** Historical `FETCH` backfills NEVER write into `LiveTrack`. Because each group rides its own QUIC stream (and `Order::Descending` or network reordering can deliver group `11`'s header before group `10`'s), `LiveTrack` admits any unique `key: u64` inside the active live window (ordering/indexing active ring slots by `key` within a bounded reorder window, tracking `live_head = max(key)` separately from ring insertion order so a late lower key inside the live window is delivered to live readers rather than permanently skipped). Every group carries `prev: Prev { First, Group(prev_key), Unknown }` enforcing `prev_key < key` (making predecessor cycles unrepresentable) and `first_frame: u64` (`0` for normal intact groups; `k > 0` for cold middle-relay failover slots or front-shed open groups).
  - **Unbounded group lifetime via live sliding window (zero `Pace`, `Flight`, `Refly`, or `Head` lending):** Enforce single-frame ceiling `MAX_FRAME_BYTES = 32 MiB`, and maintain a configurable per-group live sliding window (default `32 MiB`) on open groups: when an open group exceeds its live window (for example a long-running `moq_json::stream` log, long-lived Group `0` catalog, or `0.22` single-group stream > 32 MiB), drop the oldest frame(s) from the front of the slot by releasing their `SliceRef`s and advancing `first_frame += 1`. Live readers already attached from frame `0` (including on `Compression::Deflate` tracks, where each active reader maintains its own per-group inflater dictionary) stream unboundedly forever, and `Start::Position(G, k)` failover continues seamlessly whenever the new source still holds frame `k` (`k >= first_frame`), compressed or not, because relays forward compressed slices verbatim and attached readers keep their inflater state. Report `StreamError::Evicted` only when `k < first_frame` (a reader fell behind or failover lost frame `k`), or to a late-joining reader that never received frames `0..first_frame` (matching `rs/moq-json/src/stream/mod.rs:24-25` and `rs/moq-net/src/model/group/consumer.rs:837-844`). Because `first_frame > 0` excludes front-shed groups from `GroupCache`, `GroupCache` stays completely free of partial/front-shed eviction, `Pace`, `Flight`, `Refly`, and `Head` lending.
  - **Per-track `Compression` and opaque `ext` passthrough:** `TrackInfo` holds `compression: Compression { None, Deflate }` and optional `ext: Option<SliceRef>` (`<= 4 KiB`); each `Frame` holds optional `inflated_size: Option<u32>` (present on `Deflate` tracks, validated `<= MAX_FRAME_BYTES` per `drafts/draft-lcurley-moq-flate.md:70`) and optional `ext: Option<SliceRef>` stored in the same `StreamSlab` and billed to the group's byte budget (`None` for native `moq-lite-08`). Compressed tracks store compressed frame slices + `inflated_size` in `StreamSlab` for zero-reencode relay passthrough (including to `moq-lite-07` and `Meta = 1`), inflating/deflating strictly at host API or compressed<->uncompressed bridge boundaries and avoiding dual-buffered `PlainState::pins`. Zero IETF types or sparse object IDs.
  - **Clean group termination & cache handoff hook:**
    - `Complete { end_ts: Option<u64> }` (`None` = implicit/snapshot end solving `#12885`, `Some(end_ts)` = explicit end/pause) -> offered to `GroupCache::insert` iff `first_frame == 0`.
    - `Incomplete(Cause::{Declared, Truncated})` -> committed frames stay readable to live readers AND offered to `GroupCache::insert_incomplete(cause)` iff `first_frame == 0` (`Declared` is reserved strictly for an authoritative local writer `Drop`/`abort()` or local `FetchHandler`; EVERY incomplete group received over an upstream session via bare `FIN` / `FETCH_GROUP` End Tag 0 or cut short locally by transport crash / expiry reset is tagged `Truncated`; both stay retained under normal shard budget/`max_age`, upgradeable to `Complete`, and never treated as a proven `GROUP_END` boundary).
    - `Skipped { key, prev }` (permanent publisher retraction; recorded as a skipped link and forwarded to live readers).
    - `TrackEnd { last_key: Option<u64>, end_ts: Option<u64> }` -> terminal; wakes every reader cleanly.
  - **Per-reader local `max_delay` (zero `eviction.departed` ghost maps, zero 5-map `expiry::Wakes`):**
    - Store `arrived_at: Instant` on every group slot in the ring.
    - Each reader cursor tracks delivered keys within the live window (handling out-of-order arrivals without skipping late lower keys inside `max_delay`), checks `now - successor.arrived_at > reader.max_delay` (or ring tail overrun) locally, emits an advisory local `Dropped(start_key, end_key)` event, and NEVER expires `live_head` (`#14658` impossible by construction).
    - Because `LiveTrack` is decoupled from `GroupCache` capacity, `GroupCache` at `capacity = 0` NEVER evicts or stalls live delivery.
  - **Linear wake tickets (`Owed`):** Model reader wakeups with linear `Owed` wake tickets and clear-then-recheck protocol so no frame, group end, or track end can strand a parked reader.
- **Core `LiveDatagrams` (`rattle/live_datagrams`):**
  - Fixed-capacity power-of-2 ring backed by `slab_store` slices (storing `ts`, payload `SliceRef`, and optional opaque `ext: Option<SliceRef>` for MOQT datagram Object Properties), strictly monotonic writer publish sequence, zero shared `unread` mutation by readers, local `max_delay` expiry on read, linear `Owed` wake tickets, and clean track-end signaling (absorbing the deleted `quest/0.24/relay-fast-path/datagram-spmc-fanout.md` directly into `0.23`).
- **Companion `Mode::Timing` track:**
  - Lightweight timing-only ring storing `(group_key, prev, frame_ts_deltas, end_ts)` with zero payload/size fields and independent lifecycle so `moq-transcode` can publish timing without starting encoders or colliding with payload tracks.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across both crates.
  - Prove unique `key` admission within the live reorder window (late lower keys within the window delivered once; duplicate keys rejected), acyclic `prev < key`, `frame_bytes <= 32 MiB`, bounded live sliding-window bytes (`<= live_window_bytes`) with exact `first_frame` monotonicity on front drop, exact `slab_store` slice release on front drop/ring overwrite/track close (zero leaks), no duplicate delivery per reader cursor, local `max_delay` never skips `live_head`, and linear `Owed` wake discharge on every close/append/end path.
- **Verification & MIR upload:**
  - Bounded Rattle interpreter cases + translated Rust tests (debug, release, ASan, Miri) covering out-of-order group arrival (`11` before `10`), `> 32 MiB` sliding-window streaming logs (`first_frame` advancement + slow-reader `Evicted`), and compressed passthrough + `klaw` multi-reader/slow-reader/ring-wrap/close liveness checks + single-thread and multi-worker fanout micro-benchmark confirming low instructions/msg/reader.
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Graduate reusable Rattle data-plane and routing crates into moq](/quest/0.23/moq-net-redesign/graduate-rattle-deps.md) - provides `rattle/slab_store` and `rattle/moq_coding`

## Related

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - connects `TrackBridge` and `TrackReader` to `LiveTrack`
- [Implement sans-IO Service::MoqPush publisher and listener state machines in Rattle](/quest/0.24/rattle-kixel-push/moq-push-session.md) - `0.24` push session building on `rattle/live_track`

## Hosts

- linux - proving `rattle/live_track` and `rattle/live_datagrams` with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
