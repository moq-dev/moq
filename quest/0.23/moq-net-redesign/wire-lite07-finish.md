# [M] Finish moq_wire_lite07/06 tracks stream, datagrams, and review fixes

## Goal

Complete the remaining Rattle `moq_wire_lite`, `moq_wire_lite07`, and `moq_wire_lite06` compatibility work deferred from [moq-dev/moq#14932](https://github.com/moq-dev/moq/pull/14932) ahead of [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md): implement the `moq-lite-07` Tracks Stream (`0x8`), implement `moq-lite-05` / `moq-lite-06` datagram groups, and fix all three Major review findings from `#14932`, proving all invariants in 64-bit Rattle MIR, verifying bidirectional interop in `rattle/lite07_cases`, and uploading refreshed MIR.

Non-goals: modifying `rattle/moq_lite08*` or `rattle/moq_wire_ietf*`, changing any published wire format (`moq-lite-01..07`), or cutting `rs/moq-net` over (owned by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)).

## Plan

Split 2026-12-30 (maintainer, `/quest-plan` 24h repository audit): ✅ extract pure-Rattle `moq_wire_lite*` completion out of [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) into a parallel Wave 3b quest so it is MIR-proven and reviewed independently before the Rust host cutover (rejected: keeping `moq_wire_lite*` completion inside the monolithic `cutover-rs.md` PR).

Runs in parallel with [streaming-pull-core.md](/quest/0.23/moq-net-redesign/streaming-pull-core.md) and [wire-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md), and gates [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md).

- **`moq-lite-07` Tracks Stream (`0x8`):**
  - Replace the `NOT_SUPPORTED` refusal on `moq-lite-07` stream `0x8` in `rattle/moq_wire_lite07` with full bidirectional track-listing support matching shipping `rs/moq-net` (`broadcast.tracks()` and `rs/moq-archive`), reusing the listing shape established by `rattle/moq_lite08` and enforcing peer `ScopeView` permits on every track listing message.
  - Bound peer-controlled track-listing queues and maps by explicit limits well above real use (`AGENTS.md`).
- **`moq-lite-05` and `moq-lite-06` datagram groups:**
  - Bridge the single-frame groups that `moq-lite-05` and `moq-lite-06` carry as QUIC datagrams (matching `rs/moq-net/src/lite/datagram.rs`) inside `rattle/moq_wire_lite06` (and shared helpers in `rattle/moq_wire_lite`), routing cleanly through `live_datagrams` / `track_bridge` without leaking version-specific logic into core crates.
- **Resolve the 3 Major findings deferred from `#14932`:**
  1. `rattle/moq_wire_lite/src/feed.rt:224`: bound `told` spans strictly below `live_key` too so historical/older drops or gaps below `live_key` cannot grow `told` past `MAX_TOLD` unboundedly.
  2. `rattle/moq_wire_lite06/src/peer.rt:1045`: replay `subscribe::Answer::Drop` spans received before an implicit `moq-lite-03` / `moq-lite-04` start once `live.start` resolves instead of silently discarding them.
  3. Recheck revoked subscribe permissions on pending `TRACK` replies inside the adapter before emitting frames or opening streams (not relying solely on host-side checks at `cutover-rs.md`).
- **Verification & MIR upload:**
  - Prove `#![never_panics]` and `#![total]` across `moq_wire_lite`, `moq_wire_lite07`, and `moq_wire_lite06`, and extend `rattle/lite07_cases` (`interop.rs` and `older.rs`) with bidirectional tests against shipping `rs/moq-net` covering `moq-lite-07` `0x8` Tracks Stream (including live updates and revocation), `moq-lite-05`/`-06` datagram groups, bounded `told` below `live_key`, pre-start `moq-lite-03`/`-04` Drops, and mid-pending `TRACK` permission revocation.
  - Run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, ASan, Miri (on the `miri`-marked `lite07_cases` subset), `quest check`, and `just ci`.

Public API: none. Wire: completes permanent published `moq-lite-01..07` compatibility in Rattle with no wire changes.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - wires these completed `moq-lite-01..07` adapters into `rs/moq-net`
- [Refactor moq_lite08 and kixel_moq to unified streaming SUBSCRIBE](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md) - parallel Wave 3b Rattle adapter quest

## Hosts

- linux - proving Rattle crates, MIR upload, ASan, and Miri run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
