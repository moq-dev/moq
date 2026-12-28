# [M] Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle

## Goal

Implement the writer-side failover bridge and public subscription composer in native Rattle as small, single-owner, `#![never_panics]`, `#![total]`, memory-bounded sans-IO crates (`rattle/track_bridge` ~1.0–1.2k LOC + `rattle/track_reader` ~700 LOC), plus a slim deterministic **cache + failover oracle** and `klaw` liveness suite verifying the complete core engine (`live_track` + `group_cache` + `fetch_coalesce` + `route_node` + `health_monitor` + `track_bridge` + `track_reader`):

- **`rattle/track_bridge`:** Owns the single upstream `SUBSCRIBE` per `(Identity, track)` (plus split-horizon diamond secondary when an excluded peer forces an alternate upstream) and executes automatic path migration using `Start::Position(G, next_frame)` so BOTH long-lived Group `0` catalogs AND mid-GOP `GOAWAY` failover continue seamlessly with zero I-frame retransmission and zero reader-side failover machinery (`resume::Reader` deleted).
- **`rattle/track_reader`:** Implements the single-range public subscription API (`Start::{Latest, Live { max_delay }, Time(t), Oldest}`, bounded `End`, `priority`, `order`, `update()`) by composing `GroupCache`/`FetchCoalescer` (`< live_key`) with `LiveTrack` (`>= live_key`) gap-free and duplicate-free.

Non-goals: wire encoding/decoding (owned by Wave 3 adapters), multi-range `Range[]` subscriptions, reader-side `Vec<Copy>` / `Recover` / `Cap` / `Continues ID`, or `rs/moq-net` cutover.

## Plan

Completes Wave 2 and absorbs deleted `quest/0.24/formal-invariants/moq-net-failover-chain.md` and `quest/0.24/relay-fast-path/spmc-fanout.md`'s writer-side failover design into `0.23`.

- **`rattle/track_bridge` (1 writer per `(Identity, track)` + `Start::Position(G, k)` failover):**
  - **Single upstream `SUBSCRIBE`:** Maintain 1 active writer per `(Identity, track)` feeding one `LiveTrack` (with `max_delay = max` of live downstream readers, clamped to `Publisher Max Age`), plus at most one split-horizon secondary when a downstream peer excludes the primary route (`O(upstreams)`, never `O(viewers)`).
  - **Automatic path migration (`GOAWAY`, drain, better route, `HealthMonitor::penalize`, or hard crash):**
    - Suppose `LiveTrack` currently has Group `G` open with committed frames `0..k` (`next_frame = k`, whether `G` is a 2s video GOP or a 12-hour Catalog Group `0`).
    - Open `SUBSCRIBE(Start::Position { group: G, frame: k })` on Route B (selected by `RouteNode::decide()`):
      1. **Normal overlap:** Route B streams `GROUP(key=G, prev, frame_start=k)` -> frames `k, k+1, ...`, so frame `0` (I-frame) is NEVER retransmitted.
      2. **Overlap race:** If Route A delivers frames `k, k+1` while Route B's `SUBSCRIBE` is in flight, `TrackBridge` (sole writer) skips `idx < next_frame` in `O(1)`, appends `k+2, ...` into the SAME `LiveTrack` Group `G`, and drops Route A once Route B catches up.
      3. **Route B behind Route A:** Route B parks its sender cursor at frame `k` and starts sending as soon as frame `k` arrives.
      4. **Cold middle relay serving `Start::Position(G, k)`:** Forwards `Start::Position(G, k)` upstream, marks its transient `LiveTrack` slot with `first_frame = k` (NOT promoted to `GroupCache`), and streams `k..` straight through; any brand-new viewer joining that middle relay wanting frame `0` sees `first_frame > 0` and fetches complete `G` via `FETCH(Key(G))`.
      5. **Hard crash where Route B lacks `G`:** Route B answers `SUBSCRIBE_DROP(G)` or `live_group > G` -> `TrackBridge` closes `G` as `Incomplete::Truncated` (keeping committed `0..k` for live readers and as a cache fallback that still misses upstream when an origin/route can serve the whole `G`) and continues cleanly on `live_group`.
  - **Source-closure vs terminal error (`#9627`) and finished-track retryable refusals (`#14738`):** Transport death / `UNROUTABLE` / `GOING_AWAY` removes the route in `RouteNode` and triggers automatic failover (waiting on `RouteNode::decide()` linear `Waiting` tickets while an alternate or reconnect route is pending); terminal application errors on a healthy session end the track cleanly.
    - Decided 2026-12-28 (maintainer, `/quest-import` triage of `#14738`): ✅ fold `#14738` into `0.23/moq-net-redesign` and **fail the reader consistently on persistent retryable `Internal` refusals on finished tracks** regardless of whether any group was already delivered, honoring settled PR `#13487` (`Fill::refuse_groups`, `rs/moq-net/src/model/track/fill.rs:1659-1667`) (rejected: reversing `#13487` to skip as a gap in both cases; patching legacy `0.22` `rs/moq-net/src/model/front.rs` + `rs/moq-net/src/model/resume/reader.rs` + `js/net`). Damaged archive objects already surface as final `MalformedTrack` gaps since `#14734`.
  - **Cache handoff & health feedback:** Offer `first_frame == 0` groups to `GroupCache` tagged with their exact cause (`Complete` on `GROUP_END`/`GROUP_END_AT`, `Incomplete::Declared` ONLY from an authoritative local writer `Drop`/`abort()` or local `FetchHandler`, or `Incomplete::Truncated` for EVERY incomplete group received from an upstream session via bare `FIN` / `FETCH_GROUP` End Tag 0 as well as local crash/reset so multi-hop relays never let a truncated prefix hide a complete upstream copy; never promoting cold-relay `first_frame > 0` failover slots or front-shed slots), record permanent `SUBSCRIBE_SKIP(key, prev)` links in `GroupCache`, forward advisory `SUBSCRIBE_DROP` to live readers without caching, and report payload-only progress timestamps to optional `HealthMonitor`.
- **`rattle/track_reader` (single-range public timestamp composer):**
  - Support the complete public single-range subscription surface:
    - `Start::Latest`: attach directly to `LiveTrack` (0 RTT warm, 1 RTT cold).
    - `Start::Live { max_delay }`: open `LiveTrack` reader AND fire parallel `FETCH(LiveBack(max_delay)..BeforeLatest)` on RTT 0 (warm relays normalize `LiveBack(D)` into `Time(live_ts - ticks(D))..BeforeKey(live_key)` on timed tracks or use the live-arrival proof rule on scale-less tracks per [`rattle/group_cache`](/rattle/README.md), so relative and absolute viewers coalesce 100%).
    - **Cold live-join lookback gap closure (clamped to `LiveBack(max_delay)`):** Because `SUBSCRIBE(Latest)` and parallel `FETCH(LiveBack(max_delay)..BeforeLatest)` travel on separate streams, upstream can resolve `FETCH` when group `10` is latest (returning `< 10`) and then resolve `SUBSCRIBE(Latest)` at `live_key = 11` once group `11` opens. Keep `Start::Live { max_delay: Some(Duration::ZERO) }` distinct from `Start::Latest` (so `update()` widening `max_delay` later knows the initial bound). Once both `FETCH_OK` (`Resolved End` / `Largest Key`) and `SUBSCRIBE_OK` (`Live Key`) arrive, clamp the gap-fill span to the requested `LiveBack(max_delay)` window: when `max_delay == Some(Duration::ZERO)`, the lookback window is empty so NO gap-fill `FETCH` is issued; when `max_delay > 0` (or `None`) and keys within the requested lookback window fall between `fetch_covered_end` and `live_key` (e.g. group `10`), `TrackReader` issues a bounded follow-up `FETCH` covering `[max(lookback_start, fetch_covered_end), BeforeKey(live_key))` before switching to `LiveTrack`, guaranteeing zero lost groups within the requested window.
    - `Start::Time(t)` / `Start::Oldest`: query `GroupCache` (5-line `Prev`-chain hit check) + `FetchCoalescer` for `[start, BeforeKey(live_key))`, then hand off seamlessly at `live_key` to `LiveTrack` (or end cleanly on bounded `End::{Latest, BeforeLatest, Key, BeforeKey, Time}`).
  - **Dynamic `update(priority, order, max_delay)`:** Forward scalar updates to `LiveTrack` / `TrackBridge` AND forward `priority` changes to any active in-flight `FETCH` (emitting `FETCH_UPDATE { Priority }` on open `FETCH` streams so DVR/backfill priority tracks live changes); if `max_delay` widens into newly uncovered past, fire 1 bounded `FETCH` for the newly uncovered span without mutating `SUBSCRIBE` backwards.
  - **Gap-free, duplicate-free join boundary:** Strict boundary cursor `boundary_key = live_key` (with lookback-clamped cold-race gap fill when `fetch_covered_end < live_key`) guarantees every requested group `< boundary_key` within the subscription window comes from `FETCH` and every group `>= boundary_key` comes from `LiveTrack` with zero duplicates and zero lost groups across `Order::Ascending` and `Order::Descending`.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across both crates.
  - Prove single-writer exclusivity per `LiveTrack`, `Position(G, k)` overlap frame deduplication (`idx < next_frame` skipped; emitted frames strictly contiguous `0, 1, 2, ...` or `first_frame, ...`), cold-relay `first_frame > 0` exclusion from `GroupCache`, source-closure failover vs healthy terminal error distinction (`#9627`), and `TrackReader` `FETCH`/`LiveTrack` boundary non-duplication, cold-join gap closure (`fetch_covered_end < live_key`), and bounded `End` termination.
- **Slim deterministic cache + failover oracle & `klaw` verification:**
  - Build a clean deterministic reference oracle and `klaw` liveness test suite covering: `Prev` gap resolution, `#12885` snapshots, `Incomplete::Declared` (authoritative local writer/FetchHandler hit) vs `Incomplete::Truncated` across both 1-hop and 2-relay (`Origin -> R1 -> R2`) topologies (R1 loses upstream mid-group `G`, sends `0..k` + bare `FIN` to R2 -> R2 stores `Truncated` -> DVR `FETCH(Key(G))` on R2 misses through R1 to Origin, retrieving whole `G` and upgrading both caches to `Complete`, falling back to `0..k` only when upstream fails), `Publisher Max Age`, `capacity = 0` including `#14710`'s warm-relay `SUBSCRIBE_DROP(0..1)` -> late `Insert(0)` -> `Fetch 0` scenario (proving the redesigned engine, which forwards advisory `SUBSCRIBE_DROP` without caching and single-flights fetches at `capacity = 0`, never hangs on it), 500-viewer thunder-herd `LiveBack` + mixed `Time(t)` 1x backbone coalescing, cold live-join `FETCH(BeforeLatest)` vs `SUBSCRIBE(Latest)` gap race (group 10 between `FETCH` largest 10 and `SUBSCRIBE` live key 11), mid-`FETCH` priority retune (including max-priority aggregation across shared waiters), Group `0` long-lived catalog `GOAWAY`, mid-GOP `GOAWAY` zero-I-frame-retransmit, Route A/B overlap races, cold middle-relay failover, hard crash missing `G`, split-horizon diamond relays, `#9627` source-closure vs terminal error, and `#14738` direct + relayed finished-track persistent retryable `Internal` refusals (failing the reader consistently whether 0 groups or >=1 groups were delivered before the refused range).
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Implement unified interned RouteNode, ScopeView, and HealthMonitor sidecar in Rattle](/quest/0.23/moq-net-redesign/route-node.md) - provides `rattle/route_node` and `rattle/health_monitor`

## Related

- [Implement moq-lite-08 and kixel-00 MoQ wire adapter in Rattle](/quest/0.23/moq-net-redesign/wire-lite08.md) - Wave 3 wire adapter driving `TrackBridge` and `TrackReader`
- [Implement isolated moq-lite-07 and moq-lite-01..06 compatibility adapter](/quest/0.23/moq-net-redesign/wire-lite07-compat.md) - Wave 3 legacy compat adapter
- [Implement isolated moq-transport adapter with opaque ext property proxying](/quest/0.23/moq-net-redesign/wire-ietf.md) - Wave 3 IETF edge/client adapter
- [#14710](https://github.com/moq-dev/moq/issues/14710) - `capacity = 0` warm-relay `SUBSCRIBE_DROP(0..1)` -> late `Insert(0)` -> `Fetch 0` scenario verified in the slim oracle (closed by `/quest/0.23/moq-net-redesign/cutover-rs.md`)
- [#14738](https://github.com/moq-dev/moq/issues/14738) - finished-track persistent retryable `Internal` refusal consistency invariant (closed by `/quest/0.23/moq-net-redesign/cutover-rs.md`)

## Hosts

- linux - proving `rattle/track_bridge` and `rattle/track_reader` and running `klaw` checks with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
