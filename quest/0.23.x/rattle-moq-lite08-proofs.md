# [M] Prove moq_lite08 span accounting, stream credit, liveness, and host bounds in Rattle MIR

## Goal

Add crate-level 64-bit Rattle MIR specifications (`rattle/moq_lite08/specs/Lib.antt` and companion specs in `rattle/moq_wire_ietf` and `rattle/moq_host`) closing the verified proof gaps in the Rattle protocol and host layer:

1. **`rattle/moq_lite08/specs/Lib.antt`:**
   - Prove `Tracked::is_span_settled` bounded span accounting (no prematurely settled spans and no uncounted gaps).
   - Prove `Streams` unidirectional stream credit & preemption invariants (`rattle/moq_lite08/src/transport.rt`: control/live headroom preservation, bounded open streams `<= MAX_SENDING`, and priority preemption safety).
   - Prove `Serve::deadline()` / `Session::deadline()` liveness witness: whenever `stop_passed_at` is set, a `Sending` stream is blocked past arrival with `max_delay`, or an outgoing bounded `SUBSCRIBE` awaits delayed uni streams after `FIN`, `deadline()` returns `Some(at)` so an event-driven host always wakes.
   - Prove slab `SliceRef` conservation across `moq_lite08` (making leaked slices unrepresentable or proving every held slice is released on close/cancel/reset).
2. **`rattle/moq_wire_ietf` & `rattle/moq_host` bounds and slot-table specs:**
   - Prove `moq_wire_ietf::Serve` open-stream queue bound (`sending.len() <= MAX_SENDING`) in MIR.
   - Prove `moq_host::Origin` track-number uniqueness (no live `titles` entry overwritten on `u32` wrap, and `numbers`/`titles` stay bijective across `open`/`pin`/`unpin`/`forget`/`retire`).
   - Prove `moq_host::Readers` free-list invariants (`free` indices are distinct and `< places.len()`, `places[i].is_none()` iff `i in free`, and `count()` equals the exact number of occupied slots), `object.rt::Live.early` and `Parts.polled`/`notes` queue bounds, and replace `for _ in 0..usize::MAX` loop bounds in `moq_host` (`origin.rt:163`, `track.rt:2855`, `cast.rt:1049`, `pulls.rt:102,405`) with proved termination measures.

Non-goals: proving `mir2rs`, `snek js`, or `rustc`; proving `route_node` `advertise == forward` (tracked in [route-node-proofs.md](/quest/0.23.x/route-node-proofs.md)); deduplicating `moq_lite08::Serve` onto `TrackReader` (tracked in [moq-lite08-serve-via-track-reader.md](/quest/0.23.x/moq-lite08-serve-via-track-reader.md); land in either order, though deduplicating first reduces proof surface).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ add crate-level Rattle MIR specs for `moq_lite08`, `moq_wire_ietf::Serve` bounds, and `moq_host::Origin` IDs in `0.23.x` so protocol bounds, deadlines, and slab release are mechanically proved in MIR (rejected: leaving `moq_lite08` without a crate-level `specs/Lib.antt`).

Updated 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ expand `moq_host` MIR coverage to `Readers` free-list consistency, `Live.early` / `Parts.polled` / `notes` peer-queue bounds, and real termination measures replacing `for _ in 0..usize::MAX`.

### Steps

1. **`rattle/moq_lite08/specs/Lib.antt`:**
   - Specify and prove `Tracked::is_span_settled` span coverage, `Streams` credit/headroom/preemption invariants in `transport.rt`, `deadline().is_some()` whenever a timed state is active (`STOP_GRACE`, `Max Delay`, post-`FIN` grace), and `SliceRef` release conservation on `close`/`cancel`/`reset`.
2. **`rattle/moq_wire_ietf/specs/` & `rattle/moq_host/specs/`:**
   - Prove `Serve.sending.len() <= MAX_SENDING` across all `moq_wire_ietf::Serve` transitions.
   - Prove `Origin` `numbers <-> titles` bijection and non-collision on wrap in `rattle/moq_host/src/origin.rt`.
   - Prove `Readers` free-list / `count()` consistency in `rattle/moq_host/src/track.rt`, peer-queue bounds (`Live.early`, `Parts.polled`, `Eight.notes`/`Ietf.notes`), and real termination measures for `for _ in 0..usize::MAX` loops.
3. **Negative controls, trust boundary docs, & MIR upload:**
   - Run negative mutation checks (dropping a `deadline()` branch, removing the `Serve.sending` bound, or skipping collision check in `Origin::numbered`) to confirm `snek prove` catches every violation.
   - Update `rattle/README.md` (`What is proven` and the proven-vs-tested table) accurately.
   - Run `snek prove --write` + `snek upload` for affected packaged crates, then `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - 64-bit Rattle MIR specifications and proofs for `moq_lite08`, `moq_wire_ietf`, and `moq_host`

## Related

- [Fix Rattle protocol deadlines, bounds, route settle, Origin IDs, and StreamSlab leaks](/quest/0.23/moq-net-redesign/rattle-protocol-bounds-and-liveness.md) - immediate `0.23` bug fixes that this quest proves mechanically in MIR
- [Deduplicate moq_lite08::Serve onto track_reader::TrackReader](/quest/0.23.x/moq-lite08-serve-via-track-reader.md) - shrinks `moq_lite08::Serve`'s proof surface
- [Prove track_reader Past, fetch_coalesce InFlight, and Shard::live_back in Rattle MIR](/quest/0.23.x/rattle-past-and-coalescer-proofs.md) - sibling Rattle MIR spec closure

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
