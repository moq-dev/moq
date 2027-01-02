# [M] Rewrite moq-mux fMP4/CMAF import/export bridge in native Rattle

## Goal

Rewrite the fMP4/ISOBMFF (`rs/moq-mux/src/container/{fmp4,mp4,isobmff.rs}`) import/export orchestration, fragment/segment/PTS-DTS-rollover state machines, and MoQ group-boundary planning in a modular `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_mux_fmp4`) built over `moq-dev/kodecs`'s native-Rattle `kodecs-mp4`, emit it into `rs/moq-mux` via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), delete `mp4-atom` and the hand-written Rust fMP4/MP4 state machines, and keep every container parity, fuzz, and interop test green.

Non-goals: duplicating low-level MP4 box parsing owned by `kodecs-mp4`; rewriting MPEG-TS (split into [ts-bridge.md](/quest/0.24/rattle-mux/ts-bridge.md)) or MKV/FLV/text containers; changing published `rs/moq-mux` public APIs or container wire formats.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former combined `fmp4-and-ts-bridges.md` so each 50k+ LOC container bridge lands cleanly as its own `[M]` quest.

### Steps

1. **fMP4 / CMAF bridge (`rattle/moq_mux_fmp4`):**
   - Consume `kodecs-mp4` (via `[external]` Rattle dependency when exposed by `moq-dev/kodecs`, else clean sans-IO adapter over parsed box/fragment events) and implement import (`moov`/`moof`/`mdat` track discovery, init-segment caching, sample/keyframe/edit-list timestamp scaling, seekable range import) and export (bounded fragment builder, `moov` synthesis, bounded time-range export) in `#![never_panics]` `#![total]` Rattle with bounded memory invariants proven in 64-bit MIR.
   - Delete `mp4-atom` from `rs/moq-mux` and root `Cargo.toml` once no caller remains.
2. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete superseded hand-written Rust fMP4/MP4 modules, update `rs/moq-mux/README.md` with the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, `just test interop --changed origin/main`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle fMP4/CMAF container state machines and 64-bit MIR proofs

## Required

- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - establishes `kodecs-mp4` adoption ahead of the Rattle bridge rewrite
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux MPEG-TS import/export bridge and ST 2022-7 RTP/PCR arithmetic in native Rattle](/quest/0.24/rattle-mux/ts-bridge.md) - sibling `moq-mux` container bridge

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
