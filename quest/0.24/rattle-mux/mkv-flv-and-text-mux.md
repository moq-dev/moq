# [M] Rewrite moq-mux MKV/EBML, FLV, bitstream framing, and text captions in native Rattle

## Goal

Rewrite the remaining container, codec-bitstream framing, and caption modules in `rs/moq-mux` - MKV/EBML (`src/container/mkv/`), FLV (`src/container/flv/` over `kodecs-flv`), raw/codec bitstream packetizers & depacketizers (H.264, H.265, AV1, VP9, Opus, AAC over `kodecs-*`), and WebVTT/TTML/STPP text parsing (`src/container/text/`) - in modular `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_mux_mkv`, `rattle/moq_mux_flv`, `rattle/moq_mux_frame`), emit them via `snek`/`mir2rs`, and delete `ebml-iterable`, `scuffle-av1`, `roxmltree`, `bitstream-io`, and the hand-written Rust framing modules.

Non-goals: duplicating codecs owned by `moq-dev/kodecs` (`kodecs-{flv,h264,h265,opus,aac}`); rewriting fMP4/MPEG-TS here (owned by [fmp4-and-ts-bridges.md](/quest/0.24/rattle-mux/fmp4-and-ts-bridges.md)); changing published `rs/moq-mux` public APIs or wire formats.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace `ebml-iterable`, `scuffle-av1`, `roxmltree`, `bitstream-io`, and hand-written Rust MKV/FLV/bitstream/text parsers in `rs/moq-mux` with proven native Rattle crates (rejected: keeping third-party Rust parsers in `moq-mux`).

### Steps

1. **MKV/EBML & FLV (`rattle/moq_mux_mkv`, `rattle/moq_mux_flv`):**
   - Implement bounded sans-IO EBML/Matroska element parser/writer and Cluster/SimpleBlock/Tracks import/export state machine in native Rattle (deleting `ebml-iterable`; if `moq-dev/kodecs` adds a reusable `kodecs-mkv`, consume it via `[external]` instead of duplicating).
   - Implement FLV import/export MoQ bridge over `kodecs-flv` (`[external]` Rattle crate or `mir2rs` seam), proving bounded frame buffers and non-panicking varint/timestamp math in 64-bit MIR.
2. **Codec bitstream framing & captions (`rattle/moq_mux_frame`):**
   - Move Annex-B/AVCC/HVCC framing, AV1 OBU/sequence-header parsing (deleting `scuffle-av1`, reusing/graduating `kixel-ai/snek/rattle/av1_sequence` where helpful), VP9/Opus/AAC packetization, and WebVTT/TTML/STPP XML caption parsing (deleting `roxmltree` and `bitstream-io`) into `#![never_panics]` `#![total]` Rattle with host-input bounds proven in 64-bit MIR.
3. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete the superseded Rust modules and third-party dependencies, document the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, fuzz corpus replay, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle container, bitstream, and caption parsers with 64-bit MIR proofs

## Required

- [Adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - upstream `kodecs-flv` adoption before rewriting the FLV bridge in Rattle
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux fMP4/CMAF and MPEG-TS import/export bridges in native Rattle](/quest/0.24/rattle-mux/fmp4-and-ts-bridges.md) - sibling `moq-mux` container migration

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
