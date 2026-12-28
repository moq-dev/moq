# [M] Implement moq-lite-08 and kixel-00 MoQ wire adapter in Rattle

## Goal

Implement the primary native wire protocol adapters (**`moq-lite-08-wip`** edge pub/sub + bounded pull, and **`kixel-00-wip` `Service::Moq` (`0x20..0x2F`)** mesh routing + loop-free `SUBSCRIBE_PATH` / `FETCH_PATH` / `DATAGRAMS_PATH`) in native Rattle as small, single-owner, `#![never_panics]`, `#![total]`, memory-bounded sans-IO crates (`rattle/moq_lite08_wire`, `rattle/moq_lite08`, and `rattle/kixel_moq`, `<= ~1,000` LOC each, ~2.5k LOC total), driving `rattle/route_node`, `rattle/track_bridge`, `rattle/track_reader`, `rattle/group_cache`, `rattle/live_track`, and `rattle/live_datagrams`.

Non-goals: `moq-lite-01..07` compatibility (owned by [wire-lite07-compat.md](/quest/0.23/moq-net-redesign/wire-lite07-compat.md)), `moq-transport` IETF support (owned by [wire-ietf.md](/quest/0.23/moq-net-redesign/wire-ietf.md)), `Service::MoqPush` (`0x30..0x3F`, stays in [rattle-kixel-push](/quest/0.24/rattle-kixel-push/README.md)), or `rs/moq-net` cutover.

## Plan

Runs in Wave 3 in parallel with [wire-lite07-compat.md](/quest/0.23/moq-net-redesign/wire-lite07-compat.md) and [wire-ietf.md](/quest/0.23/moq-net-redesign/wire-ietf.md). Implements the specification in [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md) and [draft-lcurley-kixel](/drafts/draft-lcurley-kixel.md).

- **Wire codecs (`rattle/moq_lite08_wire`, `<= ~1,000` LOC):**
  - Exact codecs for all `moq-lite-08` messages (`SETUP` with strict RFC 3986 `path-abempty [ "?" query ]` target validation, edge flat `ANNOUNCE`, uni `GOAWAY`, 1-RTT `AUTH` / `AUTH_GRANT` / `AUTH_ERROR`, `TRACKS` with Track Resync always on, `DATAGRAMS` / `DATAGRAMS_UPDATE` / `DATAGRAMS_INFO`, `SUBSCRIBE` / `SUBSCRIBE_UPDATE` / `SUBSCRIBE_OK` / `SUBSCRIBE_END` / `SUBSCRIBE_DROP` / `SUBSCRIBE_SKIP`, `FETCH` / `FETCH_UPDATE { Priority }` / `FETCH_OK` / `FETCH_GROUP` / `FETCH_MISSING`, and uni `GROUP` in both `Payload` and `Timing` modes).
  - Encode/decode `Prev::{First, Unknown, Group(prev_key)}` rejecting `prev_key >= key` as `PROTOCOL_VIOLATION`.
  - Encode/decode `TrackInfo` flags (`0x1 = Has Ext` with `<= 4 KiB` opaque `ext`, 0 wire bytes when `0`; `0x2 = Deflate` for per-track DEFLATE stream framing), `DatagramsInfo` flags (`0x1 = Has Ext`, with the same `ext` as `TrackInfo`), per-frame `[Inflated Size (i)]` on both live `GROUP` and `FETCH_GROUP` payload frames when `TrackInfo.Flags & 0x2` is set (validating against `MAX_FRAME_BYTES` before inflating per `drafts/draft-lcurley-moq-flate.md:70`), `GROUP` `has_ext` flag (`0x1`, per-frame `ext_len | ext_bytes` when `1`), and datagram types `0x0` (plain) and `0x1` (`has_ext`, carrying per-datagram `ext_len | ext_bytes` when `1`).
  - Zero `0x6 TRACK` stream, zero `Range[]`/`Range ID`, zero `SUBSCRIBE_OLD`, zero `Min Age`, and zero routing messages in `moq-lite-08`.
- **Sans-IO `moq-lite-08` session driver (`rattle/moq_lite08`, `<= ~1,000` LOC):**
  - **Linear stream lifecycle (`Half`/`Ending`):** Every uni/bidi stream enforces valid open -> messages -> clean `FIN` or reset transition (`SUBSCRIBE_END` + immediate `FIN`, `FETCH` closing with immediate client `FIN` OR remaining open for optional `FETCH_UPDATE { Priority }` messages -> `FETCH_OK` + items + server `FIN`, `GROUP_END`/`GROUP_END_AT` + `FIN` for complete, bare `FIN` for incomplete).
  - **1-RTT startup:** Unsolicited connection-credential `AUTH_GRANT` (or `AUTH_ERROR` + `FIN`) on bidi `0x7` at session start alongside early `ANNOUNCE`/`SUBSCRIBE`/`FETCH` gating (bounded early-stream queue).
  - **Active `ScopeView` permits:** Every announced path, published route, live `GROUP` frame, `FETCH` item, and datagram checks an active `ScopeView` permit from `rattle/route_node`; narrowing/revocation cuts streams immediately with `UNAUTHORIZED`.
  - **Bounded peer resources:** Enforce explicit limits on active subscribes, concurrent fetches, in-flight groups, single-frame size (`<= 32 MiB`), live sliding-window group retention, tracks, announces, credentials, and frame pre-allocation buffers.
  - **Direct mapping to core:** `SUBSCRIBE` (`Latest` or `Position(G, k)`) drives `TrackBridge` / `LiveTrack` directly; `FETCH` (`Oldest | Key | Time | LiveBack`, `max_groups = 0` for `TRACK_INFO`/`LOCATE`, plus `FETCH_UPDATE { Priority }`) drives `GroupCache` + `FetchCoalescer` directly; per-track DEFLATE streams forward compressed slices verbatim between compressed hops.
- **`kixel-00-wip` `Service::Moq` mesh adapter (`rattle/kixel_moq`, `<= ~600` LOC):**
  - Reuse `rattle/moq_lite08_wire` and `rattle/moq_lite08` framing shifted by `+0x20` (`0x20` Group, `0x22` Subscribe, `0x23` Fetch, `0x28` Tracks, `0x29` Datagrams).
  - Attach `SUBSCRIBE_PATH` / `FETCH_PATH` / `DATAGRAMS_PATH` hop chains (`<= 32` hops, immediately resetting the stream with `CANCELLED` on any cycle containing the local `NodeId` and then proceeding as if the peer had refused with `UNROUTABLE`, permanently eliminating 3-relay loop `#13406`).
  - Pass opaque `ext` bytes transparently across `kixel-00` hops so `moq-transport` Track/Object Properties survive multi-hop relay clusters end-to-end with 0 bytes overhead when `has_ext == 0`.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across all three crates.
  - Prove valid wire grammar & canonical encode-decode round-trips, `prev_key < key` enforcement, linear stream `Half`/`Ending` completion (no orphaned stream handles or trailing bytes after `SUBSCRIBE_END`/`FETCH` FIN), bounded maps/queues/buffers, active `ScopeView` permit check on every egress byte, and `SUBSCRIBE_PATH`/`FETCH_PATH` loop rejection.
- **Verification & MIR upload:**
  - Bounded Rattle interpreter cases + translated Rust tests (debug, release, ASan, Miri) + multi-hop `klaw` schedules (1-RTT auth/discovery/fetch, `Position(G, k)` failover on `GOAWAY`, `FETCH` `max_groups=0` `LOCATE`, timing-only mode, opaque `ext` round-trip across 3 `kixel-00` hops for both groups and `0x1` datagrams, 3-relay loop rejection `#13406`, and live `ScopeView` revocation mid-group).
  - Document the proven-vs-tested trust boundary, run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload MIR to `https://mir.moq.dev` via `snek upload`, and pass `snek upload --check` and `just ci`.

Public API: none. Wire: implements unpublished `moq-lite-08-wip` and `kixel-00-wip` `Service::Moq` (`0x20..0x2F`) in Rattle.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Required

- [Implement single-writer TrackBridge failover, TrackReader composer, and slim oracle in Rattle](/quest/0.23/moq-net-redesign/track-bridge-and-reader.md) - provides the redesigned core engine

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - wires `moq_lite08` and `kixel_moq` into `rs/moq-net` / `rs/moq-wire-lite`

## Hosts

- linux - proving `rattle/moq_lite08*` and `rattle/kixel_moq` with bwrap-free `snek-v0.2.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
