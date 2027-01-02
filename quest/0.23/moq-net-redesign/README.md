# [S] Redesign moq-net and moq-lite-08 in native Rattle for 0.23

## Goal

Replace `0.22`'s `rs/moq-net` (`~218k` non-test LOC) and `js/net` (`~90k` non-test LOC) with a clean-slate, native-Rattle core built around **`moq-lite-08` as king** (`~17–19k` LOC across small, isolated, single-owner `#![never_panics]` `#![total]` sans-IO Rattle crates proven in 64-bit MIR), while keeping the public relative/absolute timestamp subscription API, automatic path migration, permanent `0.22` (`moq-lite-07`) rollout compatibility, and `moq-transport` support for both clients and relay edges.

Once all child quests merge, verify the combined proof, MIR-upload, interop, mixed `0.22 <-> 0.23` cluster rollout, and 64-worker relay performance bar, file an issue in `kixel-ai/rattle2` to retire its superseded `0.22` `moq_*` shadow ports, and delete this epic `README.md` to close [#14627](https://github.com/moq-dev/moq/issues/14627).

Non-goals:
- Porting `0.22`'s `moq-lite-07` multi-range `SUBSCRIBE` / `Misses` / `Hole::Old` / `resume::Reader` / `Flight` / `Head`-lending state machine into Rattle (retiring `quest/0.24/rattle-sansio-sessions/` in favor of this redesign).
- Dropping published wire versions (`moq-lite-01..07` and `moq-transport` stay supported via isolated edge adapters; `moq-lite-07` relay routing stays permanent per `AGENTS.md`).
- Cutting `rs/moq-auth` or `js/auth` over to Rattle (stays in [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md)) or porting `Service::MoqPush` (stays in [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md)).

## Plan

Settled maintainer decisions (2026-12-28, `/quest-plan` redesign spike):

1. **Group identity (`key = start_ts`, `prev: Prev`):**
   - ✅ Keep `key: u64` = strictly increasing `start_ts` in `Track.timescale` (or `0, 1, 2, ...` when `timescale == 0`) and add explicit predecessor link `Prev::{First, Group(prev_key), Unknown}` (`prev_key < key`) on every group (rejected: switching primary group keys to dense sequential `group_id: u64`, which breaks stateless on-demand transcription / encoding that cannot guess the count of earlier groups).
   - Preserves 1:1 key compatibility with `0.22` (`moq-lite-07` `Group Start`), proves arbitrary silent gaps empty in 1 varint, fixes `#12885` snapshot/catalog time seeks, and gives a 5-line provable local `Start::Time(t)` cache hit rule.
2. **Automatic path migration (`Start::Position(group, frame)` in single-writer `TrackBridge`):**
   - ✅ Move failover out of N readers (`resume::Reader`) into 1 writer (`TrackBridge`) driving one `LiveTrack` per `(Identity, track)`, keeping `Start::Position { group, frame }` on `SUBSCRIBE` and `frame_start` on `GROUP` so long-lived Group `0` catalogs resume on Group `0` and mid-GOP `GOAWAY` avoids retransmitting frame `0` (I-frame), while tagging cold-relay failover slots `first_frame > 0` so `GroupCache` caches only `first_frame == 0` groups (rejected: resuming only at `G + 1`; keeping reader-side `resume::Reader` / `Vec<Copy>`).
3. **Single-range public `Subscription` + 1x backbone bandwidth:**
   - ✅ Collapse `Subscription.ranges: Vec<Range>` to a single range (`start`, `end`, `priority`, `order`, `max_delay`), keeping `Start::{Latest, Live, Time, Oldest}` and bounded `End` semantics while guaranteeing 1x backbone bandwidth across concurrent relative and absolute subscribers: `TrackBridge` opens 1 upstream `SUBSCRIBE` per `(Identity, track)`, `GroupCache` clips cached spans first, warm relays normalize relative `LiveBack(D ms)` (converting `D` to `Track.timescale` ticks on timed tracks, or arrival-time on scale-less tracks) into concrete `Time(live_ts - ticks(D))..BeforeKey(live_key)` so relative and absolute requests coalesce identically, and `FetchCoalescer` single-flights and sub-span-clips concurrent misses (including at `capacity = 0`) (rejected: keeping multi-range `Range[]` on `moq-lite-08` and core `Subscription`; allowing relative and absolute fetches to duplicate backbone traffic).
4. **`moq-transport` (IETF) support for both clients and relay edges via opaque `ext`:**
   - ✅ Keep core `moq-net` 100% IETF-free (zero `ietf::Version`, sparse object IDs, or `group::state::Relay`/`Wire`), add one optional bounded opaque `ext` field on `TrackInfo` (`<= 4 KiB`) and `Frame` (1 flag bit on `moq-lite-08`/`kixel-00`, 0 wire bytes when unused), and keep an isolated `moq_wire_ietf` adapter (~4.5k LOC, Draft-22/23 primary + basic 18/20) for both clients and relay edges that packs/unpacks MOQT Track/Object Properties (tagged with the source MOQT draft inside the adapter's `TrackInfo.ext` envelope) for safe end-to-end proxying across `kixel-00` relays (rejected: dropping relay-side `moq-transport` property proxying; keeping IETF types embedded in core `moq-net`).
5. **Target milestone and implementation language:**
   - ✅ Execute directly in native Rattle (`snek`) for `0.23` rather than patching `0.22`'s Rust/TS engine or deferring to `0.24` (rejected: incremental Rust refactor in `0.23`; deferring redesign to `0.24`).
6. **Per-track DEFLATE compression in `moq-lite-08` and core `moq-net`:**
   - ✅ Keep per-track `Compression::Deflate` in `moq-lite-08` (`TrackInfo` flag bit) and core `moq-net` so `catalog.json`, `moq-json`, and `moq-stats` retain wire compression across `0.22` and `0.23` without changing JSON payloads (rejected: dropping transport DEFLATE from `moq-lite-08`; moving compression into `catalog.json` payloads).
7. **Unbounded group lifetime via live sliding window (no hard 32 MiB group-life ceiling):**
   - ✅ Keep single-frame size capped at `32 MiB`, but do NOT cap total group lifetime at `32 MiB`: `LiveTrack` maintains a bounded per-group live sliding window (default `32 MiB`, configurable) that drops oldest frames from the front of an open group by advancing `first_frame += 1` (keeping long-lived `moq_json::stream` logs, Group `0` catalogs, and `0.22` `> 32 MiB` groups working seamlessly without re-introducing `Pace`, `Flight`, `Refly`, or `Head` lending, while `GroupCache` caches only intact `first_frame == 0` groups) (rejected: hard 32 MiB group-size ceiling that breaks `moq_json::stream` and `0.22` single-group logs).
8. **`@moq/net` (`js/net`) runtime floor (`snek-v0.3.0` `snek js` `mir2llvm` `wasm32` + ESM top-level `await`):**
   - ✅ Updated 2026-12-30 (maintainer, `/quest-plan` 24h audit after `kixel-ai/snek#592` deleted `mir2wasmgc`): target `snek-v0.3.0`'s `snek js` (`mir2llvm` `wasm32`, standard WebAssembly with no WasmGC floor, ESM top-level `await load()`, and `"workerd"` static-module export; promoting [the Snek 0.3.0 bump](https://github.com/moq-dev/moq/pull/15179) into `0.23`) as the primary `0.23` `@moq/net` backend, with a thin edge-only pure-TS client as contingency only if `snek-v0.3.0` slips; do not build throwaway glue on `snek-v0.2.0`'s deleted `mir2wasmgc` backend. Both paths unconditionally preserve published `moq-lite-01..07`, `moq-lite-08-wip`, and `moq-transport` (rejected: targeting removed `mir2wasmgc` in `0.23.0`; defaulting immediately to thin TS without trying `snek-v0.3.0`).
9. **Incomplete / dropped group retention in `GroupCache` (`bare FIN`, `end == None`):**
   - ✅ Retain `first_frame == 0` dropped/aborted incomplete groups in `GroupCache` under normal shard budget and `max_age` eviction while reserving `Incomplete::Declared` (served as a direct hit) strictly for authoritative local writers (`Drop`/`abort()`) and local `FetchHandler`s, and storing EVERY incomplete group received over an upstream session (bare `FIN` on a `GROUP` stream, or IETF/legacy incomplete end) or locally cut short as `Incomplete::Truncated` (so every relay hop asks upstream when reachable and falls back to held `0..k` frames only if upstream fails; neither counts as a proven `GROUP_END` boundary), preserving `group-finish-end.md` and `moq-archive` replay tests and removing the contradictory "serves only complete groups" clause from `AGENTS.md` (rejected: refusing to cache dropped incomplete groups; treating upstream bare `FIN` as an authoritative multi-hop hit).
10. **`route_node` symmetry and proofs split from [#14811](https://github.com/moq-dev/moq/issues/14811) (2026-12-28, on [#14768](https://github.com/moq-dev/moq/pull/14768) and `/quest-import`):**
   - ✅ Land `route_node` in `#14768` so `track-bridge-and-reader` proceeds immediately, and split [#14811](https://github.com/moq-dev/moq/issues/14811) into two quests: one in `0.23` (`[M]`, done) to enforce uniform client/relay `advertise == forward` via one router/outbox invariant in `kixel_relay`/`kixel_node` for all unavailability-capable peers (clients and `SETUP`-negotiated `kixel-00-wip` routing relays, adding a `SETUP`-negotiated per-link claim unavailability signal rather than forging origin `CLAIM_FLOOR` revisions, synced to shipping `rs/kixel-net` via `ported.txt` parity, while frozen `moq-lite-07` and un-negotiated routing links keep immediate fail-fast `Unroutable`), and [route-node-proofs.md](/quest/0.23.x/route-node-proofs.md) (`[L]`, `0.24`, closes `#14811`) to prove `advertise == forward` (for unavailability-capable peers once `wire` drains to `None`) and `decide()` waiter-wakeup completeness in cross-crate Rattle MIR off the `0.23.0` critical path (rejected: restructuring `kixel_relay`/`kixel_node` inside `#14768`; single `[L]` quest in `0.23`; deferring all of `#14811` to `0.24`).
   - ✅ Keep `advertise == forward` a rule for relays and clients alike, since the two should operate the same way ([#14837](https://github.com/moq-dev/moq/pull/14837) adds that to `VISION.md`; rejected: narrowing it to clients only; filtering relay claims in `route_node/peers.rt`).
   - ✅ Drop speculative interning/numbering of `Path`, `Identity`, and `NodeName` inside `kixel_node`'s internal maps from scope until a profile shows it pays (`Names` keeps giving small numbers to active broadcasts and `(broadcast, track)` pairs).
11. **Stream everything, never block: unified `SUBSCRIBE` without `FETCH` in `moq-lite-08` and `kixel-00` (2026-12-29, `/quest-plan`):**
   - ✅ Eliminate the HoL-blocking single-stream `0x3 FETCH` (`0x23` in `kixel-00`) and `FETCH_PATH` from `moq-lite-08-wip` and `kixel-00-wip`, unifying all live, cached, historical, and metadata reads onto single-range `0x2 SUBSCRIBE` delivering every group on its own unidirectional `0x0 GROUP` stream (concurrency bounded by transport flow control, not protocol-imposed ordering; recorded in `VISION.md` with published/IETF wire exception; rejected: keeping single-stream `FETCH`; reusing one stream sequentially across groups).
   - ✅ Drop `Max Groups` entirely (eliminating HoL buffering before `SUBSCRIBE_OK`) and add wire-internal `Mode::Info (0x2)` on `SUBSCRIBE` for zero-group metadata/span probes, keeping public Rust and JS `Subscription` focused on `Payload` / `Timing` only (rejected: keeping optional `Max Groups` pagination; exposing `Mode::Info` on public `Subscription`).
   - ✅ Wait live until `End` when a bounded `SUBSCRIBE` specifies future `End = Key(K) | BeforeKey(K) | Time(T)` (while `End = Latest | BeforeLatest` resolves immediately to the current live edge, empty on an empty track), stream open groups live until `GROUP_END` / `GROUP_END_AT` (or bare `FIN` / reset) on bounded `SUBSCRIBE`, and stream frames of in-progress upstream pulled groups immediately as they arrive (with flow-control backpressure and mid-group `Position(key, k)` failover on upstream loss) without whole-group buffering in relays (rejected: clamping all `End != None` to `Largest Key + 1`; snapshotting open groups as `Incomplete`; group-granular buffering on historical pulls).
   - ✅ Use bare `FIN` on the `SUBSCRIBE` control stream for bounded/info completion while the track may still be live, reserving `SUBSCRIBE_END` + `FIN` for track end; collapse `SUBSCRIBE_SKIP`, old `SUBSCRIBE_DROP`, and `FETCH_MISSING` into one `SUBSCRIBE_DROP` carrying a 1-byte `Reason` (`0x0 = Permanent`, proven empty and cacheable, inheriting `SKIP` `0x3A` retraction rules; `0x1 = Retryable`, dropped/evicted/unservable for this subscription only).

Standing rules across all child quests:
- **Implementer routing (maintainer, 2026-12-28):** Every quest in `quest/0.23/moq-net-redesign/` sets `## Role: advice` so `quest next` excludes it from the `astra-opus` A/B split and never puts Codex/Astra on its `models` list; when dispatching from `/quest-run` or `/quest-yolo`, run on **Claude Opus (`claude-opus-5-6`)** (never Codex/Astra; prefer Opus over Neon from the `advice` ladder).
- **Modular single-owner Rattle crates:** Keep each new Rattle core/wire crate small (`<= ~1,000-1,500` LOC where practical), single-owner (`&mut self` + events), `#![never_panics]`, and `#![total]`, bounding every peer-controlled map, queue, and buffer by spent credit or a documented limit well above real use (`AGENTS.md`).
- **Acyclic layering:** `rattle/kixel_{route,relay,node}` own link/mesh routing primitives with zero dependency on `rattle/moq_*`; core `moq` crates (`live_track`, `group_cache`, `route_node`, `health_monitor`, `track_bridge`, `track_reader`) have zero wire-version or IETF knowledge; wire adapters (`moq_lite08`, `moq_wire_lite{,06,07}`, `moq_wire_ietf`) sit cleanly above core.
- **Trust boundary:** Rattle proves 64-bit MIR (`core`/`alloc`) only. `mir2rs`, `snek js` (`mir2llvm` `wasm32`), `rustc`, `klaw` liveness checks, ASan/Miri, and wire interop remain tested only. Every crate documents its proven-vs-tested boundary explicitly.
- **Proving and MIR uploads:** Run `snek prove --check` on Linux (`x86_64` or `aarch64`) with bwrap-free `snek-v0.3.0`, upload new/updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek upload --check` and `just ci`.

Execution waves:

- **Wave 1 (Spec & Rattle foundations, parallel):**
  1. Done: [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md) and [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md) specify the initial `moq-lite-08-wip` / `kixel-00-wip` wire protocol (unified onto streaming `SUBSCRIBE` without `FETCH` in Wave 3b below)
  2. Done: [`rattle/`](/rattle/README.md) has `slab_store`, `rangemap`, `kixel_route`, `kixel_relay`, `kixel_node`, and `moq_coding`, with parity tests against the Rust
- **Wave 2 (Isolated core Rattle engine crates):**
  3. Done: [`rattle/`](/rattle/README.md) has `live_track` (with timing tracks) and `live_datagrams`
  4. Done: [`rattle/`](/rattle/README.md) has `group_cache` and `fetch_coalesce`, tested through `cache_cases`
  5. Done: [`rattle/`](/rattle/README.md) has `route_node`, `scope_view`, and `health_monitor`, tested through `route_cases`. One rule in `kixel_relay` now decides what both clients and relays are told and where their requests go; cross-crate MIR proofs of that are deferred to `0.24` ([route-node-proofs.md](/quest/0.23.x/route-node-proofs.md), closing [#14811](https://github.com/moq-dev/moq/issues/14811))
  6. Done: [`rattle/`](/rattle/README.md) has `track_bridge` and `track_reader`, tested through `bridge_cases`, which joins all of these into relays. The docs of both say what a wire adapter has to do for them
- **Wave 3 (Isolated wire protocol adapters & pre-cutover fixes, parallel):**
  7. Done: [`rattle/`](/rattle/README.md) has `moq_lite08_wire`, `moq_lite08`, and `kixel_moq`, tested through `lite08_cases`, which joins sessions of both into relays. What joins a session to the route table, the bridge, and the cache lives in `moq_host` since 14e, and in that harness (`hub.rt`, `node.rt`)
  8. Done: [`rattle/`](/rattle/README.md) has `moq_wire_lite07`, `moq_wire_lite06`, and what they share in `moq_wire_lite`, tested through `lite07_cases` against the `rs/moq-net` that ships
  9. Done: [`rattle/`](/rattle/README.md) has the `moq-transport` adapter in the `moq_wire_ietf*` crates, tested through `ietf_cases`. The docs of `Link` say what a host has to do for it
  10. Done: `rattle/moq_wire_ietf` subgroup FIN honors `header.has_end` / `EndOfGroup` without masking resets, carrying `Cause::Closed` / `Finish::Closed` through `live_track`, `track_bridge`, `track_reader`, `moq_wire_lite{,06,07}`, `moq_lite08`, and `moq_wire_ietf`
  11. Done: `rattle/scope_view`, `rattle/kixel_relay`, and `rattle/route_node` support prefix-scoped `exclude_hidden` with MIR proofs, tested through `route_cases` (temporary per-level `.stats` `exclude_nested`/`exclude_nested_exact` rules and `allows_routing` split removed)
- **Wave 3b (Zero-HoLB unified `SUBSCRIBE`, streaming pull, & `lite07` finish, before cutover):**
  12. Done: [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md), [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md), [vectors/protocol/lite08.json](/vectors/protocol/lite08.json), and [AGENTS.md](/AGENTS.md) unify `moq-lite-08-wip` and `kixel-00-wip` onto streaming `SUBSCRIBE` without `FETCH`
  13. Done: `rattle/fetch_coalesce`, `rattle/track_bridge`, and `rattle/track_reader` stream in-progress and out-of-order pull groups with backpressure, mid-group `Position(key, k)` failover, open live groups on bounded reads, `Max Delay` live-threshold/snapshot exemptions, ordered IETF `Past::serve_ordered`, and unified `Permanent`/`Retryable` drops, tested through `cache_cases` and `bridge_cases`
  14. Done: `rattle/moq_lite08_wire`, `rattle/moq_lite08`, and `rattle/kixel_moq` delete `0x3`/`0x23 FETCH`, `SUBSCRIBE_SKIP`, and `FETCH_PATH` and unify all live, cached, historical, timing, and `Mode::Info` reads onto streaming `0x2 SUBSCRIBE` with uni `0x0 GROUP` streams, priority-aware uni stream credit, pull backpressure, `Max Delay` live-threshold/snapshot exemptions, subscriber-side bounded span accounting, and `SUBSCRIBE_DROP(Permanent|Retryable)` retraction, tested through `lite08_cases`
  14b. Done: `rattle/moq_wire_lite{,06,07}` implement `moq-lite-07` `0x8` Tracks Stream, `moq-lite-05`/`-06` datagram groups, adapter-enforced `Pass`/`TrackReply` subscribe permits, bounded `Feed::told` below `live_key`, and `moq-lite-03`/`-04` pre-start Drop replay, tested through `lite07_cases` against shipping `rs/moq-net`
- **Wave 3c (One node host & pre-cutover bug fixes, parallel; all gate 15):**
  14c. Done: [`rattle/`](/rattle/README.md) has `moq_host`, what a node keeps between its sessions, tracks, and routes, for `moq-lite-01` to `-07` ([#15076](https://github.com/moq-dev/moq/pull/15076))
  14d. Done: `rattle/moq_host` has datagram tracks, track lists, tracks on demand, `FetchHandler`, deflate, a cache governor, and failover for `moq-lite-01` to `-07` ([#15091](https://github.com/moq-dev/moq/pull/15091))
  14e. Done: `rattle/moq_host` speaks `moq-lite-08`, `kixel-00`, and `moq-transport` drafts 18, 20, 22, and 23 as well, and relays between any two versions ([#15092](https://github.com/moq-dev/moq/pull/15092))
  14f. Done: `rattle/track_reader` and `rattle/fetch_coalesce` keep the groups that come before `SUBSCRIBE_OK` says where a look back starts, and start a `Time` only at a proven group ([#15135](https://github.com/moq-dev/moq/pull/15135))
  14g. [Fix Rattle protocol deadlines, bounds, route settle, Origin IDs, and StreamSlab leaks](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md) (`[M]`, gates 15)
  14h. Done: `rattle/moq_wire_lite` serves the groups of a past range that its publisher is yet to end, or that only the live track has, once each, instead of `SUBSCRIBE_DROP`
  14i. Done: `rattle/moq_wire_lite`, `rattle/track_bridge`, and `rattle/moq_host` preserve `Feed`'s `Start::Position` floor on finished tracks, unfollow `health_monitor::Monitor` when `TrackBridge` ends via `end`/`skip`/`drop_groups`, and reroute in-flight fetches off penalized peers ([#15207](https://github.com/moq-dev/moq/pull/15207))
  14j. [Reroute moq_host fetches on parts.ticket wakeups and formalize Feed Start::Position end contract](/quest/0.23/moq-net-redesign/rattle-failover-fetch-reroute.md) (`[S]`, gates 15)
  14k. [Bound Rattle moq-transport namespace replies by stream write credit](/quest/0.23/moq-net-redesign/ietf-namespace-reply-credit.md) (`[M]`, gates 15)
- **Wave 4 (Host cutovers & legacy deletion):**
  15. [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) (`[L]`)
  15b. ✅ [Bumped Snek to 0.3.0](https://github.com/moq-dev/moq/pull/15179) for `mir2llvm` `wasm32` ahead of 16.
  16. [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) (`[L]`)

### Closing task (this epic `README.md`, after all children merge)

1. Run full verification on Linux (`x86_64` or `aarch64`): `snek prove --check`, `snek upload --check`, `just ci`, `just test interop --all`, `just test wire-compat`, and mixed `0.22` (`moq-lite-07`) <-> `0.23` (`kixel-00-wip` / `moq-lite-08-wip` / `moq-lite-07`) relay cluster tests.
2. Run 64-worker (or host-max) relay `chat`, `fanout`, `video`, and `fetch_span` benchmarks AND a single-reader front before/after check against the pre-redesign baseline (`just bench-relay`, `just bench-profile instructions`) plus the `backing` and `evicted` retained-heap benchmarks (`StreamSlab` vs pre-redesign `frame/segment.rs`, explicitly checking lone-live-small-frame slab pinning to close [#13170](https://github.com/moq-dev/moq/issues/13170)) and confirm `GroupCache` sharding + SPMC `LiveTrack` eliminate the multi-worker track-lock contention wall without regressing 1-reader fronts.
3. Confirm every graduated/new Rattle crate documents its proven-vs-tested trust boundary accurately, file an issue in `kixel-ai/rattle2` to retire its superseded `0.22` `moq_*` shadow ports (`moq_track`, `moq_session`, `moq_front`, `track_resume`, `moq_origin`, `moq_ietf_session`, etc.), and delete this epic `README.md` to close [#14627](https://github.com/moq-dev/moq/issues/14627) and [#13170](https://github.com/moq-dev/moq/issues/13170).

Public API: breaking in `0.23` (`moq-net`, `moq-wire`, `@moq/net`, and workspace callers; settled under `phase = "breaking"`). Wire: redesigned `moq-lite-08-wip` and `kixel-00-wip` (`0x20..0x2F`), preserving `moq-lite-01..07` and `moq-transport` interoperability.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Closes

- [#14627](https://github.com/moq-dev/moq/issues/14627)
- [#13170](https://github.com/moq-dev/moq/issues/13170)

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on and deletes `#13406` `KNOWN` after cutover
- [Remove metadata frame sizes and serve timing-only metadata from moq-transcode](/quest/0.23/kixel-net/timing-only-metadata.md) - migrates `moq-transcode` timing-only metadata after cutover
- [Dynamic origin scoping and broadcast ownership](/quest/0.23/origin-scope/README.md) - public `origin::Scope` / `origin::View` / `moq-relay` auth migration backed by `rattle/route_node`
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - `0.24` Rattle `kixel` link driver and `Service::MoqPush` building on these graduated crates
- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - follow-up unboxed egress and slab-pooled `kuic` building on `LiveTrack` SPMC fanout

## Hosts

- linux - final combined `snek prove --check`, MIR upload check, and relay benchmarks run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
