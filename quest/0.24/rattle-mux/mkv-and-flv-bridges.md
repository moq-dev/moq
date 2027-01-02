# [M] Rewrite moq-mux MKV/EBML and FLV bridges in native Rattle

## Goal

Rewrite the MKV/EBML (`rs/moq-mux/src/container/mkv/`) and FLV (`rs/moq-mux/src/container/flv/` over `kodecs-flv`) container import/export state machines in modular `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_mux_mkv`, `rattle/moq_mux_flv`), emit them via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), and delete `ebml-iterable` and the hand-written Rust MKV/FLV modules.

Non-goals: duplicating FLV parsing owned by `moq-dev/kodecs` (`kodecs-flv`); rewriting bitstream packetizers or WebVTT/TTML/STPP captions (split into [bitstream-and-text-mux.md](/quest/0.24/rattle-mux/bitstream-and-text-mux.md)); changing published `rs/moq-mux` public APIs or wire formats.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former `mkv-flv-and-text-mux.md` so MKV/FLV containers and bitstream/text parsers each land cleanly as focused `[M]` quests.

### Steps

1. **MKV/EBML & FLV (`rattle/moq_mux_mkv`, `rattle/moq_mux_flv`):**
   - Implement bounded sans-IO EBML/Matroska element parser/writer and Cluster/SimpleBlock/Tracks import/export state machine in native Rattle (deleting `ebml-iterable`; if `moq-dev/kodecs` adds a reusable `kodecs-mkv`, consume it via `[external]` instead of duplicating).
   - Implement FLV import/export MoQ bridge over `kodecs-flv` (`[external]` Rattle crate or `mir2rs` seam), proving bounded frame buffers and non-panicking varint/timestamp math in 64-bit MIR.
2. **Cutover & verification:**
   - Emit via `rs/moq-mux/build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), delete the superseded Rust modules and `ebml-iterable`, document the proven-vs-tested trust boundary, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-mux`, fuzz corpus replay, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle MKV/EBML and FLV container bridges with 64-bit MIR proofs

## Required

- [Adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - upstream `kodecs-flv` adoption before rewriting the FLV bridge in Rattle
- [Graduate moq_jitter from kixel-ai/snek into native Rattle](/quest/0.23.x/rattle-moq-jitter.md) - establishes `rs/moq-mux/build.rs` and `snek rs materialize` wiring

## Related

- [Rewrite moq-mux codec bitstream framing and text/caption parsers in native Rattle](/quest/0.24/rattle-mux/bitstream-and-text-mux.md) - sibling `moq-mux` framing and captions migration

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
