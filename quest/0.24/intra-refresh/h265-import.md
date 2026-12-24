# [S] H.265 import reads the recovery-point SEI

## Goal

An HEVC stream encoded with intra refresh imports with one group per sweep and
a catalog `warmup`, the same as H.264. Today the H.265 splitter only treats
IRAP NAL types as keyframes and ignores prefix SEIs, so such a stream produces
a track with no keyframes at all and fails the group invariant.

## Plan

Decided in the 2026-10-10 audit: H.264 lands first and owns the shared warmup
measurement and catalog mutation. H.265 reuses it rather than implementing
that machinery in parallel.

- `rs/moq-mux/src/codec/h265/split.rs`: parse `NalType::PREFIX_SEI` payloads for
  payload type 6 (`recovery_point`: `recovery_poc_cnt`, `exact_match_flag`,
  `broken_link_flag`). No H.265 SEI is parsed for it yet, so walk the
  payload-type and payload-size bytes by hand the way the H.264 helper does:
  skip the two-byte NAL header, strip emulation-prevention bytes first, bound
  the walk to the RBSP, and reject a truncated `se(v)` rather than emitting a
  count. Flag the access unit a keyframe, re-inject cached
  VPS/SPS/PPS ahead of its first slice as the H.264 splitter does for a bare
  recovery point, and carry the count; `broken_link_flag` stays out of scope.
- The length-prefixed path calls `h265::hvc1_frame` directly and bypasses the
  splitter, as for H.264; share the SEI helper so `hvc1` sources form groups
  too.
- `rs/moq-mux/src/codec/h265/import.rs`: `recovery_poc_cnt` is a picture
  order count distance, the same displayed-picture semantics as H.264's
  `frame_num` distance, so the importer finds the picture whose POC is the
  recovery point's plus the count and measures `warmup` from its timestamp
  exactly as the H.264 quest does, sharing the measurement and catalog
  mutation.
- Review HEVC CRA, RADL, and RASL separately from H.264's recovery points.
  The TS export already keeps RADL pictures by NAL type, and
  `rs/moq-mux/src/container/ts/recovery_test.rs` grades actual group skips
  and recovered output for H.264 open GOP and HEVC RASL and RADL.
- Fixtures: synthetic NAL sequences beside the existing suffix-SEI tests,
  since x265's intra refresh emits no recovery-point SEI, and a
  redistributable externally encoded clip when available. An NVENC-generated
  fixture may supply that input, but validation must be a repeatable
  software-decode test in CI, not a manual check or a hardware-only gate.

## Required

- [H.264 import](/quest/0.24/intra-refresh/h264-import.md) - the shared measurement and catalog mutation, built on catalog warmup
