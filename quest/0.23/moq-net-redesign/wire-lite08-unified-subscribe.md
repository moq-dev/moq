# [M] Refactor moq_lite08 and kixel_moq to unified streaming SUBSCRIBE

## Goal

Refactor `rattle/moq_lite08_wire`, `rattle/moq_lite08`, `rattle/kixel_moq`, and `rattle/lite08_cases` to implement the updated [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md) and [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md) specifications: delete the HoL-blocking `0x3 FETCH` stream (`moq_lite08_wire/src/fetch.rt`, `moq_lite08/src/reply.rt`, and `FETCH_PATH` in `kixel_moq`), unify all live, cached, historical, and wire-internal `Mode::Info` reads onto single-range `0x2 SUBSCRIBE` delivering every group on its own unidirectional `0x0 GROUP` stream with a single `SUBSCRIBE_DROP` (`Reason::{Permanent, Retryable}`), prove all invariants in 64-bit Rattle MIR, upload refreshed MIR, and pass `just ci`, ASan, and Miri.

Non-goals: modifying `rattle/moq_wire_ietf*` or `rattle/moq_wire_lite{,06,07}` wire protocols, or cutting `rs/moq-net` / `js/net` over (handled next in [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)).

## Plan

Runs after [spec-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/spec-lite08-unified-subscribe.md) and [streaming-pull-core.md](/quest/0.23/moq-net-redesign/streaming-pull-core.md), and gates [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md).

- **Wire codecs (`rattle/moq_lite08_wire`):**
  - Delete `src/fetch.rt` and all `0x3 FETCH` / `FETCH_UPDATE` / `FETCH_OK` / `FETCH_GROUP` / `FETCH_GROUP_END` / `FETCH_MISSING` codecs and stream IDs; delete `SUBSCRIBE_SKIP` (`0x3`).
  - Update `SUBSCRIBE` (`0x2`) to encode/decode single-range `Start Kind` (`Oldest | Key | Time | LiveBack | Latest | Position(key, frame_start)`), `End Kind` (`None | Latest | BeforeLatest | Key | BeforeKey | Time`), `Mode` (`Payload | Timing | Info`), and `Max Delay opt(i)` (zero `Max Groups` field).
  - Update `SUBSCRIBE_OK` (`Type = 0x0`) with `Track Info`, `Resolved Start opt(i)`, `Resolved End opt(i)`, `Track End opt(i)`, and `Largest Key opt(i)`.
  - Update `SUBSCRIBE_DROP` (`Type = 0x2`) to carry `Start Key (i)`, `End Key (i)` (exclusive, rejecting `End Key <= Start Key`), and `Reason (8)` (`0x0 = Permanent`, `0x1 = Retryable`, rejecting unknown values as `PROTOCOL_VIOLATION`).
  - Prove canonical encode/decode round-trips and `prev_key < key` enforcement across every message in `moq_lite08_wire`.
- **Unified streaming session driver (`rattle/moq_lite08`):**
  - Delete `src/reply.rt` (removing `Phase::Holding`, the 256-group hold buffer, and single-stream `FETCH_GROUP` serialization).
  - Unify serving (`src/serve.rt`) to drive live `LiveTrack`, cached `GroupCache`, and in-flight streaming pull groups through one `Serve` state machine that opens a uni `0x0 GROUP` stream per group out of order as soon as any frame is ready, forwarding frames immediately as they arrive (zero inter-group and zero intra-group HoLB).
  - **Priority-aware uni stream credit allocation:** Allocate unidirectional stream credit across subscriptions by priority and reserve headroom for live groups and control streams (such as `GOAWAY`) so a historical backfill cannot starve concurrent live audio/video subscriptions.
  - **Backpressure & `Max Delay` exemption:** Propagate transport stream flow control into upstream pull backpressure on large pulled groups (so slow readers drain without false eviction); apply `Max Delay` ONLY at or above the spec's live threshold (`G` for an open-ended `Start = Position(G, k)` failover, otherwise the live edge resolved at join), NEVER expiring historical groups strictly below that threshold or snapshot-bounded (`End = Latest | BeforeLatest`) pulls.
  - **Empty track, future bounds, and `Mode::Info`:** Always send `SUBSCRIBE_OK` immediately even on an empty live track. For `Mode::Info`, open zero `GROUP` streams and close immediately with `SUBSCRIBE_END` + `FIN` (if track ended) or bare `FIN` (if track may still be live). For `End = Latest | BeforeLatest`, resolve immediately to the current live edge (empty span + bare `FIN` on an empty track). For `End = Key | BeforeKey | Time`, wait live until the track passes `End` or ends (`Resolved End` carries the concrete exclusive key).
  - **Bounded completion & retraction:** Stream any open live group inside a bounded span until `GROUP_END` / `GROUP_END_AT` (or bare `FIN` / reset); once every key in `[Resolved Start, Resolved End)` has settled via `GROUP` or `SUBSCRIBE_DROP` and all `GROUP` streams are acked or reset, close with `SUBSCRIBE_END` + `FIN` if the track ended, else bare `FIN` (on the receiving side, `Mode::Info` completes immediately on control termination, while bounded `Payload` / `Timing` subscriptions wait for subscriber-side span accounting over `[start_floor, Resolved End)` rather than treating an early control `FIN` as complete while an acknowledged `GROUP` stream is still unread). Reject bare `FIN` before `SUBSCRIBE_END` on open-ended non-`Info` subscriptions as `PROTOCOL_VIOLATION`. Implement `SUBSCRIBE_DROP(Permanent)` retraction (reset open `GROUP` stream with `SKIP` `0x3A`, free incomplete copies on receive, keep contradicting complete copies).
  - **Unified pulling (`src/pull.rt`):** Both live upstream subscriptions and coalesced bounded upstream pulls (including mid-group `Position(key, k)` resumptions after upstream loss) use `0x2 SUBSCRIBE` + incoming uni `0x0 GROUP` streams, feeding arriving frames directly into `LiveTrack` or the streaming pull buffer and forwarding `SUBSCRIBE_DROP(Permanent)` vs `SUBSCRIBE_DROP(Retryable)` accurately.
  - Enforce active `ScopeView` permits on every outgoing frame/message (including mid-group revocation), linear stream `Half`/`Ending` completion, and bounded per-peer maps/queues/buffers.
- **`kixel-00-wip` `Service::Moq` (`rattle/kixel_moq`):**
  - Delete `0x23 Fetch` and `FETCH_PATH`; keep `+0x20` shift (`0x20 Group`, `0x22 Subscribe`, `0x28 Tracks`, `0x29 Datagrams`) and `SUBSCRIBE_PATH` (`<= 32` hops, cycle -> reset `CANCELLED` + `UNROUTABLE`, `#13406`) for both live and bounded subscriptions, preserving transparent opaque `ext` and DEFLATE passthrough across hops.
- **MIR proofs, multi-hop zero-HoLB tests, and MIR upload (`rattle/lite08_cases`):**
  - Prove `#![never_panics]` and `#![total]` across `moq_lite08_wire`, `moq_lite08`, and `kixel_moq`, plus active-permit egress, linear stream cleanup, and loop rejection.
  - Update `lite08_cases` (`hub.rt`, `node.rt`, `wire.rt`, and tests) and add multi-hop `klaw` schedules verifying:
    1. Cached group 5 arrives immediately on its uni `GROUP` stream while missing group 4 is pulled upstream.
    2. Under congestion, frame 0 of partial group 5 streams downstream immediately while groups 8 and 7 arrive out of order and complete ahead of group 5.
    3. Mid-group upstream loss after frame `k` of a pulled group resumes on an alternate relay at `Position(key, k)` without truncation or duplicate frames.
    4. Historical backfill with a tight `Max Delay` (e.g. `Start = Time(10m ago), End = None, Max Delay = 500 ms`) delivers history below `Live Key` without expiring it while applying `Max Delay` to live groups (and `Start = Position(G, k), End = None` expires stale reconnect backlog from `G` onward under `Max Delay`); concurrent historical backfill does not starve live high-priority groups of uni stream credit.
    5. Bounded `End = Latest` streams an open live group until `GROUP_END` / `GROUP_END_AT` (bare `FIN` closes the control stream cleanly while the track stays live); delaying subscriber acceptance of an acknowledged uni `GROUP` stream until after the bounded control `FIN` arrives still delivers the group via subscriber-side span accounting; future `End = Time(T)` waits live until `T`; `SUBSCRIBE_OK` arrives immediately on an empty live track.
    6. `Mode::Info` returns `SUBSCRIBE_OK` + bare `FIN` (or `SUBSCRIBE_END` + `FIN`) with zero `GROUP` streams.
    7. `SUBSCRIBE_DROP(Permanent)` resets open streams with `SKIP` (`0x3A`), caches as empty across hops, and preserves contradicting complete copies, while `SUBSCRIBE_DROP(Retryable)` never caches as empty.
    8. `Position(G, k)` failover on `GOAWAY`, 3-relay `SUBSCRIBE_PATH` loop rejection (`#13406`), opaque `ext` + DEFLATE passthrough across 3 `kixel-00` hops, and mid-group `ScopeView` revocation.
  - Update `rattle/README.md`, run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, ASan, Miri, `quest check`, and `just ci`.

Public API: none. Wire: implements updated unpublished `moq-lite-08-wip` and `kixel-00-wip` `Service::Moq` in Rattle.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Unify moq-lite-08 and kixel-00 onto streaming SUBSCRIBE without FETCH](/quest/0.23/moq-net-redesign/spec-lite08-unified-subscribe.md) - normative wire layout for unified `SUBSCRIBE`, `Mode::Info`, and `SUBSCRIBE_DROP`
- [Stream in-progress and out-of-order pull groups in Rattle core](/quest/0.23/moq-net-redesign/streaming-pull-core.md) - core out-of-order lane accounting and frame-by-frame pull group streaming

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - ships `moq_lite08` and `kixel_moq` in `rs/moq-net` / `rs/moq-wire-lite`

## Hosts

- linux - proving Rattle crates, MIR upload, ASan, and Miri run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
