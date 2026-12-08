# [XS] Carry all 48 H.265 RExt general constraint flags from SPS into catalog

## Goal

Preserve all 48 H.265 SPS `general_constraint_indicator_flags` bits in `moq-mux`'s catalog codec strings and synthesized `hvcC` boxes so RExt (4:2:2 and 4:4:4) broadcast streams signal accurately, without changing Main or Main 10 output where bits 4..47 are already zero, and file an upstream follow-up on `moq-dev/kodecs` to expose the full 6-byte constraint flags in `kodecs-h265`.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11097](https://github.com/moq-dev/moq/issues/11097) (follow-up to merged [moq-dev/moq#10980](https://github.com/moq-dev/moq/pull/10980)). Placed in `0.22.x-later` as a Wave 2 patch-safe codec signalling fix.

Verified state on `main`:
- `rs/moq-mux/src/codec/h265/sps.rs:153-165` (`Sps::constraint_flags(&self) -> [u8; 6]`) populates only the top 4 bits (`progressive_source_flag`, `interlaced_source_flag`, `non_packed_constraint_flag`, `frame_only_constraint_flag`) and hardcodes the remaining 44 bits to zero (`[first, 0, 0, 0, 0, 0]`).
- Both `config_from_sps` (`rs/moq-mux/src/codec/h265/mod.rs:300`) and `build_hvcc` (`mod.rs:524`) consume `sps.constraint_flags()`.
- `sps.rs:9, 184-195` already imports `kodecs_h264::BitReader` and parses the fixed-offset SPS RBSP header where the 48 `general_constraint_indicator_flags` bits sit right after the 40 bits of `general_profile_space`/`tier`/`profile_idc`/`profile_compatibility_flags`.

Implementation guidance:
- Read all 6 `general_constraint_indicator_flags` bytes directly from the SPS RBSP in `rs/moq-mux/src/codec/h265/sps.rs` (avoiding a crates.io cooldown wait on `kodecs-h265`) and return them from `Sps::constraint_flags()`.
- Add unit tests with an H.265 RExt (e.g. Main 4:2:2 10) SPS fixture verifying all 6 bytes appear in both the catalog codec string and the synthesized `hvcC` box, and confirm Main/Main 10 output stays identical.
- File a follow-up issue on `moq-dev/kodecs` to expose the full 6-byte `general_constraint_indicator_flags` on `kodecs-h265`'s `ProfileTierLevel` (per `AGENTS.md` dogfooding rule).

Public API: none. Wire: none.

## Closes

- [#11097](https://github.com/moq-dev/moq/issues/11097)
