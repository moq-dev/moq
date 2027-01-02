# [M] Rewrite moq-mux codec bitstream framing and text/caption parsers in native Rattle

## Goal

Rewrite `rs/moq-mux`'s codec bitstream packetizers/depacketizers (`src/codec/*`: Annex-B/AVCC/HVCC, AV1 OBU/sequence-header, VP9, Opus, AAC over `kodecs-*`) and text/caption parsers (`src/container/{srt,ttml,vtt,text,captions}`) in a `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_mux_frame`), emit via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), and delete `scuffle-av1`, `roxmltree`, `bitstream-io`, and the hand-written Rust framing/caption modules.

Non-goals: duplicating codecs owned by `moq-dev/kodecs`; rewriting MKV/FLV (split into [mkv-and-flv-bridges.md](/quest/0.24/rattle-mux/mkv-and-flv-bridges.md)) or fMP4/TS bridges; changing published `rs/moq-mux` public APIs or wire formats.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former `mkv-flv-and-text-mux.md` so bitstream framing and text/caption parsers land cleanly as their own `[M]` quest.

### Steps

1. **Codec bitstream framing & captions (`rattle/moq_mux_frame`):**
   - Move Annex-B/AVCC/HVCC framing, AV1 OBU/sequence-header parsing (deleting `scuffle-av1`, reusing/graduating `kixel-ai/snek/rattle/av1_sequence` where helpful), VP9/Opus/AAC packetization, and WebVTT/TTML/STPP/SRT caption parsing (deleting `roxmltree` and `bitstream-io`) into `#![never_panics]` `#![total]` Rattle with host-input bounds proven in 64-bit MIR.
2. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete the superseded Rust modules and third-party parsers, document the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, fuzz corpus replay, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle bitstream framing and caption parsers with 64-bit MIR proofs

## Required

- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux MKV/EBML and FLV bridges in native Rattle](/quest/0.24/rattle-mux/mkv-and-flv-bridges.md) - sibling `moq-mux` container migration

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
