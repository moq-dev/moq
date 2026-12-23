# [S] Name NVENC's minimum size in Error::BelowMinimum

## Goal

An NVENC encode below the driver's minimum size fails with `Error::BelowMinimum` naming the driver's queried minimum width and height instead of falling back to `Error::NoEncoder` with an opaque driver refusal. Hard-coded per-GPU sizes, driver error string parsing, and a public capability probe are out of scope.

## Plan

Planned 2026-12-22 (AFK, `/quest-import` of [moq-dev/moq#13127](https://github.com/moq-dev/moq/issues/13127)): ✅ single `[S]` quest in `0.22.x`, waiting on [moq-dev/moq#13121](https://github.com/moq-dev/moq/pull/13121) (`Error::BelowMinimum`, `Candidate::below`, `unknown_minimum`) and [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442) (`NvEncGetEncodeCaps` in `kodecs-nvenc`). Rejected: hard-coding RTX 3070 Ti dimensions, parsing NVENC error text, or exposing a public capability probe.

Guidance:

1. **Dependency**: `kodecs-nvenc` 0.6.0, already pinned, needs no separate capability query: `kodecs_nvenc::encode::Encoder::open` refuses a small picture with `encode::Error::BelowMinimum { minimum, .. }`, and one over the maximum with `Error::Unsupported`, even when its other side is below the minimum. The minimum is rounded up to NV12's even sides (146x50, not 145x49).
2. **NVENC minimum helper (`rs/moq-video/src/encode/backend/nvenc.rs`)**:
   - Add `pub(super) fn below(config: &Config) -> Option<Minimum>` and wire the NVENC `Candidate` in `rs/moq-video/src/encode/backend/mod.rs` to `nvenc::below` instead of `unknown_minimum`.
   - `Candidate::below` runs only after `Nvenc::open` fails, so open the `encode::Encoder` again with the same options and return the minimum it names.
3. **Docs**: update the stale comments in `rs/moq-video/src/encode/backend/nvenc.rs`, `rs/moq-video/src/encode/backend/mod.rs` (`unknown_minimum`), and `rs/moq-video/README.md` once NVENC reports its minimum in `Error::BelowMinimum`.
4. **Tests**:
   - Hardware test in `rs/moq-video/src/encode/backend/nvenc/nvidia.rs` (`#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]`) verifying that 128x128 H.264 and H.265 fail with `Error::BelowMinimum` carrying the driver's queried minimum on the RTX 3070 Ti (`nixos` host, where driver 580.196.07 reports 145x49 for H.264 and 129x33 for H.265, so 146x50 and 130x34 rounded to even sides).

Public API: none (reuses `Error::BelowMinimum` from [moq-dev/moq#13121](https://github.com/moq-dev/moq/pull/13121); probe stays private). Wire: none.

## Hosts

- linux - NVENC backend is Linux-only

## Closes

- [#13127](https://github.com/moq-dev/moq/issues/13127)

## Related

- [NVENC AV1 encoding and shared Codec::Av1 surface](/quest/parked/av1-encode/nvenc.md) - also needs a capability query from [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442)
