# [M] Prove track_reader Past, fetch_coalesce InFlight, and Shard::live_back in Rattle MIR

## Goal

Close the verified 64-bit Rattle MIR proof gaps in `rattle/track_reader`, `rattle/fetch_coalesce`, and `rattle/group_cache` so cache-honesty, `Start::Time`/`Start::LiveBack` resolution, and in-flight pulled-group streaming are mechanically proved (not merely tested):

1. **`rattle/track_reader/specs/` (`Past` soundness against `History.antt`):**
   - Prove `Past::holder`, `Past::resolve`, `Past::settle`, `Past::next_stream`, and `Past::next_ready` against `group_cache::History.antt`:
     - `Past::holder(t)` resolves locally only at a proven boundary (`key == t`, `State::Complete { end_ts: None }` with done gap, or `State::Complete { end_ts: Some(end) }`), never returning an open or `Incomplete` group whose `end_ts` is unknown.
     - `Past::next_stream` and `Past::next_ready` never discard/release groups in a `Start::LiveBack` pull before `from` resolves, and `Past::settle` marks a range done only when every group in it was either delivered, explicitly dropped, or proven absent by `History.antt`.
2. **`rattle/fetch_coalesce/specs/` (`Lane::time_start` & `InFlight`):**
   - Specify and prove `Lane::time_start` soundness (`(self.at <= t && t <= asked) || (asked <= t && t <= self.at)` implies `self.at` is the true `History.antt` start for `Start::Time(t)`).
   - Extend `InFlight` (`rattle/fetch_coalesce/src/inflight.rt`) proofs beyond `groups.len() <= MAX_INFLIGHT` to prove per-viewer frame delivery order, no duplicate frames, linear `SliceRef` conservation across detach/leave/cancel/drop/close, and backpressure (`pause_state`) soundness.
3. **`rattle/group_cache/specs/` (`Shard::live_back`):**
   - Specify and prove `Shard::live_back` (`rattle/group_cache/src/shard.rt:580-605`) against `History.antt` (returns a start key only when the cache proves every group in the requested lookback window or hits a proven boundary, otherwise misses).

Non-goals: proving `mir2rs`, `rustc`, or host async I/O; proving `moq_lite08` session/stream invariants (tracked in [rattle-moq-lite08-proofs.md](/quest/0.23.x/rattle-moq-lite08-proofs.md)); proving `route_node` cross-crate `advertise == forward` (tracked in [route-node-proofs.md](/quest/0.24/route-node-proofs.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ close the Rattle MIR spec gaps in `track_reader`, `fetch_coalesce`, and `group_cache` in `0.23.x` so the bug classes found in `Past::holder`, `LiveBack`, and `Lane::time_start` are ruled out mechanically in MIR (rejected: relying on unit/randomized tests alone for `Past` and `InFlight`).

### Steps

1. **Specify and prove `group_cache::Shard::live_back` (`rattle/group_cache/specs/`):**
   - Add postconditions linking `Shard::live_back` to `History.antt` alongside `lookup_key`/`lookup_time`/`lookup_oldest`.
2. **Specify and prove `fetch_coalesce` (`Lane::time_start` & `InFlight`):**
   - Add MIR contracts on `Lane::time_start` (`lanes.rt`) and `InFlight` (`inflight.rt`) proving `time_start` soundness, ordered non-duplicate frame reads, backpressure state, and slice release conservation.
3. **Specify and prove `track_reader::Past` (`rattle/track_reader/specs/`):**
   - Add MIR contracts on `Past::{holder, resolve, settle, next_stream, next_ready}` tying resolved start keys and settled ledger intervals to `History.antt`.
4. **Negative controls, trust boundary docs, & MIR upload:**
   - Run negative mutation checks (e.g., re-introducing the inverted `Lane::time_start` branch, allowing `Past::holder` on `state == None`, or dropping `LiveBack` groups in `next_ready`) to confirm `snek prove` rejects every mutant.
   - Update `rattle/README.md` (`What is proven` and the proven-vs-tested table) to reflect the new proven guarantees accurately.
   - Run `snek prove --write` + `snek upload` for affected packaged crates, then `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - 64-bit Rattle MIR specifications and proofs across `group_cache`, `fetch_coalesce`, and `track_reader`

## Related

- [Fix LiveBack pre-SUBSCRIBE_OK loss, Past::holder soundness, and Lane::time_start in Rattle](/quest/0.23/moq-net-redesign/rattle-past-coalescer-fixes.md) - immediate `0.23` bug fixes that this quest proves mechanically in MIR
- [Prove moq_lite08 span accounting, stream credit, liveness, and host bounds in Rattle MIR](/quest/0.23.x/rattle-moq-lite08-proofs.md) - sibling Rattle MIR spec closure

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
