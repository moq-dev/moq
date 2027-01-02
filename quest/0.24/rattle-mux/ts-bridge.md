# [M] Rewrite moq-mux MPEG-TS import/export bridge and ST 2022-7 RTP/PCR arithmetic in native Rattle

## Goal

Rewrite the MPEG-TS (`rs/moq-mux/src/container/ts/`) import/export orchestration, PAT/PMT/SI discovery, 33-bit PCR/PTS/DTS unwrapping, ST 2022-7 RTP/PCR arithmetic (`rtp.rs`), PES assembly, bounded export packetizer, and discontinuity/keyframe group cuts in a modular `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_mux_ts`) built over `moq-dev/kodecs`'s `kodecs-mpegts`, prove ST 2022-7 RTP/PCR arithmetic natively in 64-bit MIR to close [#15195](https://github.com/moq-dev/moq/issues/15195), emit via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), and delete the hand-written Rust MPEG-TS bridge.

Non-goals: duplicating low-level MPEG-TS packet parsing owned by `kodecs-mpegts`; rewriting fMP4/CMAF (split into [fmp4-bridge.md](/quest/0.24/rattle-mux/fmp4-bridge.md)); changing published `rs/moq-mux` public APIs or wire formats.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former combined `fmp4-and-ts-bridges.md` so MPEG-TS and its `#15195` RTP/PCR proof land cleanly as their own `[M]` quest.

Updated 2027-01-01 (maintainer, `/quest-import` of [moq-dev/moq#15195](https://github.com/moq-dev/moq/issues/15195)): ✅ fold `#15195` here and prove ST 2022-7 RTP/PCR arithmetic natively in 64-bit Rattle MIR instead of adding throwaway Kani CI plumbing on doomed Rust `rs/moq-mux`.

### Steps

1. **MPEG-TS bridge & ST 2022-7 RTP/PCR (`rattle/moq_mux_ts`):**
   - Consume `kodecs-mpegts` and implement PAT/PMT/SI discovery, 33-bit PCR/PTS/DTS unwrap, PES assembly, bounded export packetizer, and discontinuity/keyframe group cuts in `#![never_panics]` `#![total]` Rattle, proving bounded PES buffers and monotonic group keys in 64-bit MIR.
   - Port `rs/moq-mux/src/container/ts/rtp.rs` (`PCR_HZ`, `PACKET_BITS`, `PACKET`, `ACCURACY`, `WRAP_MARGIN`, `Mark::{first,next,residual}`, `Packetizer::new`, `judge`, `drifting`, `clock`, `anchor`, `cut`, `place`, `sequence`, `timestamp`) into `#![never_panics]` `#![total]` Rattle and prove the ST 2022-7 RTP/PCR arithmetic in 64-bit MIR:
     - Half-wrap refusal (`WRAP_MARGIN`), including PCR at zero and just below, at, and above half-wrap.
     - Forward deltas across 33-bit `PCR_WRAP` (`kodecs_mpegts::mux_rate::PCR_WRAP`).
     - Signed residual rounding at packet boundaries (`place`) and two-leg agreement when legs join on different PCRs.
     - Overflow-free intermediate arithmetic before intentional `u16` (`sequence`) and `u32` 90 kHz (`timestamp`) truncation.
     - Explicit runtime domain bounds wired to parser/runtime validators (`Packetizer::new` upper `rate` cap at `rs/moq-mux/src/container/ts/rtp.rs:218-237` and `index >= 0` check before `cut()`'s `index as u128` cast at `rtp.rs:495-496`).
     - Independent integer reference formulas plus negative-control mutants proving a wrong wrap direction, refusal margin, or signed rounding fails proof/verification, keeping existing leg parity tests (`rs/moq-mux/tests/ts/rtp.rs`) green.
2. **Cutover & verification:**
   - Wire `rattle/moq_mux_ts` into `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete the superseded hand-written Rust MPEG-TS modules, update `rs/moq-mux/README.md` with the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, `just test interop --changed origin/main`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle MPEG-TS bridge, ST 2022-7 RTP/PCR arithmetic, and 64-bit MIR proofs

## Required

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux fMP4/CMAF import/export bridge in native Rattle](/quest/0.24/rattle-mux/fmp4-bridge.md) - sibling `moq-mux` container bridge

## Closes

- [#15195](https://github.com/moq-dev/moq/issues/15195)

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
