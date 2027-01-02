# [M] Rewrite moq-mux fMP4/CMAF and MPEG-TS import/export bridges in native Rattle

## Goal

Rewrite the fMP4/ISOBMFF (`rs/moq-mux/src/container/{fmp4,mp4,isobmff.rs}`) and MPEG-TS (`rs/moq-mux/src/container/ts/`) import/export orchestration, fragment/segment/PTS-DTS-rollover state machines, and MoQ group-boundary planning in modular `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_mux_fmp4`, `rattle/moq_mux_ts`) built over `moq-dev/kodecs`'s native-Rattle `kodecs-mp4` and `kodecs-mpegts` crates, emit them into `rs/moq-mux` via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), delete `mp4-atom` and the hand-written Rust fMP4/MP4/MPEG-TS state machines, and keep every container parity, fuzz, and interop test green.

Non-goals: duplicating low-level MP4 box or MPEG-TS packet parsing owned by `kodecs-mp4` and `kodecs-mpegts`; rewriting MKV/FLV/text containers here (split into [mkv-flv-and-text-mux.md](/quest/0.24/rattle-mux/mkv-flv-and-text-mux.md)); changing published `rs/moq-mux` public APIs or container wire formats.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace `rs/moq-mux`'s hand-written Rust fMP4/CMAF and MPEG-TS container engines with native Rattle state machines over `kodecs-mp4` and `kodecs-mpegts`, deleting `mp4-atom` (rejected: leaving ~100k+ LOC of container bridge logic in Rust).

Updated 2027-01-01 (maintainer, `/quest-import` of [moq-dev/moq#15195](https://github.com/moq-dev/moq/issues/15195)): ✅ fold `#15195` into Step 2 (`rattle/moq_mux_ts`) and prove ST 2022-7 RTP/PCR arithmetic natively in 64-bit Rattle MIR instead of adding throwaway Kani CI plumbing on doomed Rust `rs/moq-mux` (rejected: maintaining a separate Rust Kani harness in `rs/moq-mux` that this rewrite deletes).

### Steps

1. **fMP4 / CMAF bridge (`rattle/moq_mux_fmp4`):**
   - Consume `kodecs-mp4` (via `[external]` Rattle dependency when exposed by `moq-dev/kodecs`, else clean sans-IO adapter over parsed box/fragment events) and implement import (`moov`/`moof`/`mdat` track discovery, init-segment caching, sample/keyframe/edit-list timestamp scaling, seekable range import) and export (bounded fragment builder, `moov` synthesis, bounded time-range export) in `#![never_panics]` `#![total]` Rattle with bounded memory invariants proven in 64-bit MIR.
   - Delete `mp4-atom` from `rs/moq-mux` and root `Cargo.toml` once no caller remains.
2. **MPEG-TS bridge (`rattle/moq_mux_ts`):**
   - Consume `kodecs-mpegts` and implement PAT/PMT/SI discovery, 33-bit PCR/PTS/DTS unwrap, PES assembly, bounded export packetizer, and discontinuity/keyframe group cuts in `#![never_panics]` `#![total]` Rattle, proving bounded PES buffers and monotonic group keys in 64-bit MIR.
   - Port `rs/moq-mux/src/container/ts/rtp.rs` (`PCR_HZ`, `PACKET_BITS`, `PACKET`, `ACCURACY`, `WRAP_MARGIN`, `Mark::{first,next,residual}`, `Packetizer::new`, `judge`, `drifting`, `clock`, `anchor`, `cut`, `place`, `sequence`, `timestamp`) into `#![never_panics]` `#![total]` Rattle and prove the ST 2022-7 RTP/PCR arithmetic in 64-bit MIR:
     - Half-wrap refusal (`WRAP_MARGIN`), including PCR at zero and just below, at, and above half-wrap.
     - Forward deltas across 33-bit `PCR_WRAP` (`kodecs_mpegts::mux_rate::PCR_WRAP`).
     - Signed residual rounding at packet boundaries (`place`) and two-leg agreement when legs join on different PCRs.
     - Overflow-free intermediate arithmetic before intentional `u16` (`sequence`) and `u32` 90 kHz (`timestamp`) truncation.
     - Explicit runtime domain bounds wired to the parser/runtime validators so proven assumptions match production input, including an upper `rate` cap in `Packetizer::new` (`rs/moq-mux/src/container/ts/rtp.rs:218-237`) and an `index >= 0` check before `cut()`'s `index as u128` cast (`rtp.rs:495-496`).
     - Independent integer reference formulas plus negative-control mutants proving a wrong wrap direction, refusal margin, or signed rounding fails proof/verification, keeping existing leg parity tests (`rs/moq-mux/tests/ts/rtp.rs`) green.
3. **Cutover & verification:**
   - Wire both crates into `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete the superseded hand-written Rust modules, update `rs/moq-mux/README.md` with the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, `just test interop --all`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle container state machines and 64-bit MIR proofs

## Required

- [Adopt kodecs-mp4 in moq-mux](/quest/0.23.x/kodecs-mp4.md) - establishes `kodecs-mp4` adoption ahead of the Rattle bridge rewrite
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64

## Closes

- [#15195](https://github.com/moq-dev/moq/issues/15195)
