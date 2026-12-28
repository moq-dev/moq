# [M] Implement isolated moq-lite-07 and moq-lite-01..06 compatibility adapter

## Goal

Implement a strictly isolated wire compatibility adapter (~2.5k LOC total, modular `#![never_panics]` `#![total]` Rattle crates `rattle/moq_wire_lite07` + `rattle/moq_wire_lite06`, or thin Rust adapter over proven Rattle codecs where edge DEFLATE needs host `flate2`) translating published **`moq-lite-07`** (including its permanent relay routing bridge for `0.22 <-> 0.23` cluster rollouts) and **`moq-lite-01..06`** cleanly onto the redesigned core (`route_node`, `track_bridge`, `track_reader`, `group_cache`, `live_track`, `live_datagrams`), with zero `lite-07` or `lite-06` legacy concepts leaking back into core crates.

Non-goals: changing published `moq-lite-01..07` wire bytes (`AGENTS.md`: never break or drop published wire versions), supporting optional `lite-07` `Handover (0x9)` or `IETF (0x49455446)` extension streams, or cutting `rs/moq-net` over yet.

## Plan

Runs in Wave 3 in parallel with [wire-lite08.md](/quest/0.23/moq-net-redesign/wire-lite08.md) and [wire-ietf.md](/quest/0.23/moq-net-redesign/wire-ietf.md).

- **Why `moq-lite-07` bridging is clean with `(key = start_ts, prev: Prev)`:**
  - `lite-07`'s `Group Start` IS our core `key: u64`: **zero key-remapping tables** and **zero failover loss across mixed `0.22 <-> 0.23` relay clusters!**
- **`moq-lite-07` translation rules (permanent per `AGENTS.md`):**
  - **Multi-range `SUBSCRIBE` (`Range[]`, `SUBSCRIBE_UPDATE` Add/Remove/Retune):**
    - Cap peer-controlled ranges per subscription (e.g., `MAX_RANGES = 16`, rejecting excess cleanly).
    - Map each open live range onto core `TrackReader` (`SUBSCRIBE` + parallel `FETCH` for lookback) and each bounded historical range onto core `FETCH`, merging delivered groups back onto `lite-07`'s `0x0` Group streams and `SUBSCRIBE_OK` / `SUBSCRIBE_END` / `SUBSCRIBE_SKIP` / `SUBSCRIBE_DROP` / `SUBSCRIBE_OLD` messages.
    - Keep `lite-07`'s 2-varint `Min Age` / `Max Age` codec permanently (handling inbound `min = 0` locally, encoding `min = 0` when `max_delay == Some(0)`).
    - Treat inbound upstream `SUBSCRIBE_OLD` strictly as an advisory `SUBSCRIBE_DROP` (never writing `Hole::Old` into `GroupCache`!).
    - Stamp `Prev::Unknown` on inbound `lite-07` groups unless `lite-07`'s `GROUP_END(end_ts)` / `SUBSCRIBE_SKIP` explicitly proved an adjacent boundary, guaranteeing `GroupCache` never invents skips or hits across unproven `lite-07` gaps.
  - **`0x6 TRACK` info stream & `Meta = 1` (with frame sizes):**
    - Serve `0x6 TRACK` from core `FETCH(max_groups = 0)` / `TrackInfo`.
    - For `lite-07` metadata subscriptions (`Meta = 1`, which require exact frame sizes): when the upstream peer is `moq-lite-07`, preserve metadata-only upstream requests without pulling payload (matching [the moq-lite-07 draft](https://github.com/moq-dev/moq/blob/6ce04716a703e889eed4f9142a25de6e37ca6b59/drafts/draft-lcurley-moq-lite.md#L443-L453)), storing the `(group_key, prev, frame_sizes, end_ts)` entries in an adapter-owned per-track size ring shared by all `lite-07` metadata readers (keeping `live_track::Mode::Timing` 100% lite-07-free); synthesize `Meta = 1` sizes from payload `LiveTrack` / `GroupCache` frames (using `inflated_size` on `Deflate` tracks) only when upstream speaks `moq-lite-08` `Mode::Timing` (which omits frame sizes).
  - **Per-track DEFLATE (`Compression::Deflate`):**
    - Because per-track DEFLATE stays on `TrackInfo` and `moq-lite-08` (2026-12-28 maintainer decision), `lite-07` compressed group streams pass through verbatim to `lite-08` / `kixel-00` compressed streams with zero re-encoding, inflating/deflating at the adapter boundary only when bridging compressed <-> uncompressed peers (bounded inflate budget, host `flate2` outside MIR proof).
  - **Permanent `lite-07` relay routing bridge & retired pre-`0.22.4` rollout shims:**
    - Translate `lite-07` `ANNOUNCE` routing messages (`ROUTE`, `ROUTE_END`, `DEAD`, `DRAIN`, `ANNOUNCE_FLOOR`, `Path Base`, `More`, `Marked`, `Chain`, `Node` in `SUBSCRIBE`) directly into/out of `rattle/route_node` (keeping `0.22` relays interoperable during and after rollouts).
    - Do NOT re-introduce the deleted pre-`0.22.4` rollout shims: enforce strict RFC 3986 `path-abempty [ "?" query ]` on `SETUP` `Path`, omit the legacy capped-recovery `Stall` grace timer, and omit the `lite-06 -> lite-07` relay transit `Dominators` index and priority demotion.
  - **Omitted optional `lite-07` features:**
    - Do not implement optional `Handover (0x9)` or `IETF (0x49455446)` extension streams (reset/refuse cleanly per `lite-07` negotiation rules).
  - **Auth (`0x7`):** Keep `lite-07`'s 2-RTT `AUTH` / `AUTH_OK` handshake unchanged while driving `ScopeView` permits identically to `lite-08`.
- **`moq-lite-01..06` translation rules (~600 LOC):**
  - **Ingress (`moq-lite-01..06` are scale-less on receipt, matching `rs/moq-net/src/lite/track.rs:181-185` and `rs/moq-net/src/lite/group.rs:85`):** Map dense `Group Sequence` <-> `key = seq`, `prev = if seq == 0 { Prev::First } else { Prev::Group(seq - 1) }`, `timescale = 0`. For `moq-lite-05` and `moq-lite-06`, validate wire `Timescale` (non-zero) and frame timestamps on decode and deliberately drop them (since `lite-05/06` timestamps are untrusted send times rather than monotonic media time, preserving the core invariant `key = start_ts` on timed tracks).
  - **Egress (`moq-lite-05` and `moq-lite-06`, matching `rs/moq-net/src/lite/version.rs:404-416`):** Because `lite-05/06` forbid `Timescale = 0`, declare `Timescale::MILLI` and write `0` frame timestamps when serving a scale-less track to a `lite-05/06` peer (or preserve the track's declared `Timescale` and frame timestamps when serving a timed track outbound).
  - Map `lite-01..06` `SUBSCRIBE` -> core live `SUBSCRIBE`, `FETCH` -> core `FETCH`, `ANNOUNCE` -> `route_node` edge view, and `RESET_STREAM_AT` / reset for incomplete groups (`Drop`/`abort()`).
  - **Finished-track fetch below a past-the-end subscription (`#14711`):** Guarantee `rattle/moq_wire_lite06` still fetches lower groups (e.g. `175..176`) once a track finishes even when the copy's only prior subscription asked past the track's end (e.g. `700..=700` while groups `0, 175, 200` finish), never treating a subscription resolved past the track's end as proving absence of lower groups.
- **MIR proofs & bidirectional interop tests:**
  - Prove `#![never_panics]`, `#![total]`, `MAX_RANGES` / message / stream bounds, and `Prev::Unknown` soundness (never fabricating `Prev::Group` without a `lite-07` proof) in Rattle MIR for the Rattle codec/state crates (host `flate2` adapter stays outside the MIR proof boundary and is explicitly documented as tested-only).
  - Add permanent bidirectional wire-compat tests against existing `0.22` `rs/moq-net` `moq-lite-07` and `moq-lite-01..06` endpoints (live, lookback, bounded range, multi-range update, `SUBSCRIBE_OLD`, DEFLATE passthrough with `Inflated Size`, `Meta=1`, `0x6 TRACK`, pinning `lite_05_06_groups_keep_their_wire_sequence`, `a_lite06_copy_ignores_received_timestamps`, and `#14711`'s `a_copy_fed_only_past_the_end_still_asks_for_what_is_below` integration scenario from `rs/moq-net/tests/integration/finished_copy_history.rs`, and multi-relay `lite-07` `ROUTE` failover).
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: preserves published `moq-lite-01..07` wire compatibility permanently.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - provides the redesigned core engine

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - wires `moq_wire_lite07` / `lite06` into `rs/moq-net` / `rs/moq-wire-lite`
- [#14711](https://github.com/moq-dev/moq/issues/14711) - `moq-lite-06` copy fed only past the track's end must still fetch lower groups once finished (closed by `/quest/0.23/moq-net-redesign/cutover-rs.md`)

## Hosts

- linux - proving Rattle `lite-07` / `lite-06` adapter crates with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
