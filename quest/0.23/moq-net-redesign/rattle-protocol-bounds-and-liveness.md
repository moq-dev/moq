# [M] Fix Rattle protocol deadlines, bounds, route settle, Origin IDs, and StreamSlab leaks

## Goal

Fix the verified liveness, peer-bound, wakeup, and memory-leak bugs across `rattle/{moq_lite08,moq_wire_ietf,route_node,moq_host,slab_store}` ahead of [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), with deterministic regression tests for each:

1. **`moq_lite08::Serve`/`Session` deadlines & expiration (`rattle/moq_lite08/src/{serve.rt,session.rt}`):**
   - Expose `deadline()` on `Serve` and `Session` covering both `STOP_GRACE` on future-bounded subscriptions (`serve.rt:518-522, 1351-1354, 2255-2266`) and stalled `Sending` stream `Max Delay` resets so event-driven hosts never hang.
   - Fix `is_expired` (`serve.rt:710-715`) to use strict `> delay` (matching `Ring::is_stale`) and the earliest `arrived_at` across all groups strictly above `key` (not just `key_from(key + 1)`).
   - Bound outgoing bounded `SUBSCRIBE` waiting for delayed uni streams after peer control `FIN` (`session.rt:409-424, 507-527`, `pull.rt:176-186`) via a grace deadline so a peer omitting groups before `FIN` cannot wedge `Tracked` / `Coalescer` lanes indefinitely.
2. **`moq_wire_ietf::Serve` peer bounds & CPU bound (`rattle/moq_wire_ietf/src/serve.rt:128-145, 155, 217, 380-467`):**
   - Bound `Serve.sending` (matching `moq_lite08`/`moq_wire_lite` open-stream caps) and honor `max_delay` on `Reader::new` / `next_frame` so a slow `moq-transport` subscriber cannot grow `sending` unboundedly.
   - Replace `locate()`'s synchronous O(N) `for _ in first..frames` linear scan over the 32 MiB live window with a bounded lookup (binary search / timestamp index).
3. **`RouteNode::penalize` and `RouteNode::forgive` missing `settle()` (`rattle/route_node/src/decide.rt:382-411`):**
   - Call `self.settle()` after `self.node.avoid(...)` (matching `RouteNode::refused` and `RouteNode::timeout`) so prefix-covered child broadcast waiters wake, `snapshot()` invalidates, and `confirm()` runs immediately.
4. **`moq_host::Origin::numbered` unpinned leak & `u32` wrap collision (`rattle/moq_host/src/origin.rt:165-190`):**
   - Prevent unpinned `Origin::number`/`latest_number` calls from leaking entries permanently in `numbers`/`titles`, and skip occupied keys in `titles` when `self.next` wraps around `u32::MAX`.
5. **`slab_store::StreamSlab` orphaned idle slabs (`rattle/slab_store/src/store.rt:364-395, 496-555`):**
   - Return replaced idle `stream`/`small` slabs to `self.free` (or release them) after `set_size()` instead of orphaning their heap buffers until `trim()`, and keep `release_and_free` consistent with `self.free`.
6. **`moq_host` safety, bounds, backpressure, warm-relay salvage, and `Viewer` peek (`rattle/moq_host/src/{track,object,eight,session,cast}.rt`, `rattle/moq_wire_lite/src/serve.rt`):**
   - **Remote DoS (`track.rt:144-171, 2465-2477, 2613-2625`):** Never push `at == self.places.len()` onto `self.readers.free` when `Object::new` or `eight.half` fails (only recycle `at < self.places.len()`, or allocate `at` after construction succeeds), preventing a single invalid `moq-transport` `SUBSCRIBE` from undercounting `Readers::count()` and tearing down a live `TrackBridge`.
   - **Unbounded `Live.early` (`object.rt:104, 275-278`):** Bound pending `SUBSCRIBE_UPDATE`s before `SUBSCRIBE_OK` (cap or coalesce latest params / fail with `EXCESSIVE_LOAD`) so a peer cannot OOM a relay.
   - **`moq-lite-08` `Freed::Announce` stall (`eight.rt:218-228`, `session.rt:381-393`):** Have `Eight::request_of` return `None` for the `ANNOUNCE` stream (only returning `Some(stream)` for tracked peer requests) so `Session::wrote()` returns `Some(Freed::Announce)` on announce-stream backpressure relief, and ensure `Wire::Ietf` control-stream backpressure relief wakes blocked `Object` requests.
   - **Bounded internal queues & stale `Cast` view (`track.rt:351`, `cast.rt:155, 544-550, 666-672`, `eight.rt:87`, `ietf.rt:66`):** Deduplicate/clear `Parts.polled` in `track.rt` and `cast.rt` (matching `list.rt:346`), bound `Eight.notes`/`Ietf.notes`, and remove `hold.stream` from `session.views` when `Cast::view()` consumes a `Hold` (matching by stream/conn cleanly).
   - **`#15134` warm-relay gap (`track.rt:1417-1421`, `moq_wire_lite/src/serve.rt:876-883`):** Pass the active `bridge.line(...)` to `Part::salvage` on warm relays (not only when `self.local.is_some()`), and preserve `Incomplete(Cause::Closed)` groups in `id_of`.
   - **`Viewer` `peek_frame` (`#15137` cutover readiness):** Expose a non-consuming `peek_frame` metadata hook on `moq_host`'s local `Viewer` (returning next frame size & timestamp without inflating or advancing, with single-frame read pacing) so [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) preserves `rs/moq-net`'s `group::Consumer::poll_peek_frame` for `rs/moq-archive`'s shared memory budget.

Non-goals: rewriting `moq_lite08::Serve` onto `TrackReader` (tracked in [moq-lite08-serve-via-track-reader.md](/quest/0.23.x/moq-lite08-serve-via-track-reader.md)); full crate-level MIR proof suites (tracked in [rattle-moq-lite08-proofs.md](/quest/0.23.x/rattle-moq-lite08-proofs.md) and [route-node-proofs.md](/quest/0.23.x/route-node-proofs.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified Rattle protocol/liveness/bound bugs in `0.23` ahead of `cutover-rs.md` (rejected: leaving unbounded `moq_wire_ietf::Serve` or missing `moq_lite08` deadlines in `0.23.0`).

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ fold the 5 newly verified `rattle/moq_host` bugs (`Readers.free` DoS, `Live.early` OOM, `moq-lite-08` `Freed::Announce` stall, `Parts.polled`/`notes`/`Cast::hold`, and `#15134` warm-relay salvage) plus `Viewer::peek_frame` (preserving `#15137`'s `poll_peek_frame`) directly into this pre-cutover quest (rejected: creating a separate parallel pre-cutover quest; deferring non-DoS bugs to `0.23.x`; reverting `poll_peek_frame`).

### Steps

1. **`rattle/moq_lite08`:**
   - Add `Serve::deadline(&self) -> Option<Instant>` and `Session::deadline(&self) -> Option<Instant>` aggregating `stop_passed_at + STOP_GRACE`, stalled `Sending` `Max Delay` expiry, and outgoing bounded-`SUBSCRIBE` post-`FIN` grace expiry; add `Session::timeout(&mut self, now)` (or drive through `step(now)`).
   - Fix `serve::is_expired` (`serve.rt:710-715`) to check strict `>` and earliest `arrived_at` among all live groups `> key` (exposing a helper on `live_track::ring` if needed).
   - Wire `moq_host` ([#15092](https://github.com/moq-dev/moq/pull/15092)) to surface `moq_lite08::Session::deadline()` alongside `moq_wire_lite06`'s deadline.
2. **`rattle/moq_wire_ietf/src/serve.rt`:**
   - Cap `Serve.sending.len()` (shedding/evicting oldest stalled streams or pausing open-stream creation per `AGENTS.md` bounds) and wire `max_delay` through `Reader::new` / `next_frame`.
   - Make `locate()` O(log N) (binary search over frame timestamps in the group or an indexed lookup helper on `live_track`).
3. **`rattle/route_node/src/decide.rt`:**
   - Call `self.settle()` in `penalize` and `forgive` right after `self.node.avoid(...)` (verifying `route_node`'s existing MIR specs stay green).
4. **`rattle/moq_host` & `rattle/slab_store/src/store.rt`:**
   - In `Origin::numbered`, loop while `self.titles.contains_key(&number)` (bounded by `titles.len() + 1` or returning `None` if exhausted) and ensure callers either pin/retire or drop unpinned allocations cleanly without leaking map entries.
   - In `track.rt` (`asked_object`/`asked_eight`), allocate the `Readers` slot only after `Object::new` / `eight.half` succeeds (or guard `free.push` with `at < places.len()`), fix `Part::salvage` to receive the active `bridge.line` on warm relays, and deduplicate/bound `Parts.polled`.
   - In `object.rt`, cap `Live.early` (or coalesce pending `Params`) and return `EXCESSIVE_LOAD` on flood; in `eight.rt`/`session.rt`, return `None` from `Eight::request_of` for the announce stream so `Session::wrote()` emits `Freed::Announce` (and ensure IETF control-stream backpressure wakes `Object` requests); in `cast.rt`, deduplicate `Parts.polled` and clean up `session.views` in `Cast::view()`; in `moq_wire_lite/src/serve.rt`, preserve `Incomplete(Cause::Closed)` in `id_of`.
   - Add `peek_frame` on `moq_host`'s local `Viewer` (returning frame metadata without inflating/consuming) for `#15137` cutover readiness.
   - In `StreamSlab`, reclaim/free replaced idle slabs when `open`/`reuse` switches `self.stream`/`self.small` after `set_size()`, and ensure `release_and_free` never leaves a stale index in `self.free`.
5. **Regression tests & MIR refresh:**
   - Add deterministic tests in `rattle/lite08_cases`, `rattle/ietf_cases`, `rattle/route_cases`, `rattle/moq_host`, and `rattle/live_cases`/`parity` reproducing every bug above.
   - Run `snek prove --write` + `snek upload` for affected packaged crates, then `just rattle`, `just rattle-rust`, and `just check`.

Public API: none. Wire: none.

## Role

- advice - Rattle core protocol and host state machines in `moq-net-redesign`

## Related

- [Deduplicate moq_lite08::Serve onto track_reader::TrackReader](/quest/0.23.x/moq-lite08-serve-via-track-reader.md) - post-0.23 consolidation eliminating `Serve` vs `TrackReader` duplication
- [Prove moq_lite08 span accounting, stream credit, liveness, and host bounds in Rattle MIR](/quest/0.23.x/rattle-moq-lite08-proofs.md) - follows up with crate-level MIR specs
- [Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR](/quest/0.23.x/route-node-proofs.md) - proves wakeup completeness across `penalize`/`forgive`

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
