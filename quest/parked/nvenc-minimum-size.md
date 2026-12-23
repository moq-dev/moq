# [S] Name NVENC's minimum size in Error::BelowMinimum

## Goal

An NVENC encode below the driver's minimum size fails with `Error::BelowMinimum` naming the driver's queried minimum width and height instead of falling back to `Error::NoEncoder` with an opaque driver refusal. Hard-coded per-GPU sizes, driver error string parsing, and a public capability probe are out of scope.

## Plan

Planned 2026-12-22 (AFK, `/quest-import` of [moq-dev/moq#13127](https://github.com/moq-dev/moq/issues/13127)): ✅ single `[S]` quest in `0.22.x`, waiting on [moq-dev/moq#13121](https://github.com/moq-dev/moq/pull/13121) (`Error::BelowMinimum`, `Candidate::below`, `unknown_minimum`) and [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442) (`NvEncGetEncodeCaps` in `kodecs-nvenc`). Rejected: hard-coding RTX 3070 Ti dimensions, parsing NVENC error text, or exposing a public capability probe.

Guidance:

1. **Dependency bump**: once a `kodecs-nvenc` release past `0.5.0` ships the capability query from [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442), bump `kodecs-nvenc` in `Cargo.toml` (workspace pin) and regenerate `Cargo.lock` and `rs/Cargo.nix`.
2. **NVENC minimum helper (`rs/moq-video/src/encode/backend/nvenc.rs`)**:
   - Add `pub(super) fn below(config: &Config) -> Option<Minimum>` and wire the NVENC `Candidate` in `rs/moq-video/src/encode/backend/mod.rs` to `nvenc::below` instead of `unknown_minimum`.
   - Because `Candidate::below` runs only after `Nvenc::open` fails, check `codec_guid(config.codec)`, `Encoder::load()`, and `cuda_driver_present()` (or, if [Adopt kodecs-nvenc's safe one-call encoder API](/quest/0.22.x/kodecs-apis/nvenc.md) has already landed and deleted `cuda_driver_present()`, use `kodecs-nvenc`'s redesigned fallible loader directly), then open a short-lived `Encoder` on `input_context(config.input, &config.device)` to query `NV_ENC_CAPS_WIDTH_MIN` and `NV_ENC_CAPS_HEIGHT_MIN` (plus `NV_ENC_CAPS_WIDTH_MAX` and `NV_ENC_CAPS_HEIGHT_MAX` when checking whether the picture is also over the maximum).
   - Split out a pure helper (mirroring VA-API's `excluded` in `rs/moq-video/src/encode/backend/vaapi.rs`) so unit tests can inject limits directly. Treat a non-positive or unavailable cap as `None` (unknown, refuses nothing), and return `Some(Minimum { width, height })` only when the requested picture is below the queried minimum and not also excluded by a queried maximum, so size is blamed only when it is the actual reason for refusal.
3. **Docs**: update the stale comments in `rs/moq-video/src/encode/backend/nvenc.rs`, `rs/moq-video/src/encode/backend/mod.rs` (`unknown_minimum`), and `rs/moq-video/README.md` once NVENC reports its minimum in `Error::BelowMinimum`.
4. **Tests**:
   - Unit tests in `rs/moq-video/src/encode/backend/nvenc.rs` with injected limits covering width below minimum, height below minimum, unknown/omitted bounds (refusing nothing), and a picture also over the maximum (not blamed on minimum).
   - Hardware test in `rs/moq-video/src/encode/backend/nvenc/nvidia.rs` (`#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]`) verifying that 128x128 H.264 and H.265 fail with `Error::BelowMinimum` carrying the driver's queried minimum on the RTX 3070 Ti (`nixos` host, where driver 580.196.07 reports 145x49 for H.264 and 129x33 for H.265).

Public API: none (reuses `Error::BelowMinimum` from [moq-dev/moq#13121](https://github.com/moq-dev/moq/pull/13121); probe stays private). Wire: none.

## Hosts

- linux - NVENC backend is Linux-only

## Waiting

- moq-dev/moq: [moq-dev/moq#13121](https://github.com/moq-dev/moq/pull/13121) merges `Error::BelowMinimum`, `Candidate::below`, and `unknown_minimum` onto `main`. Check with `gh pr view 13121 -R moq-dev/moq --json state`.
- moq-dev/kodecs: [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442) exposes `NvEncGetEncodeCaps` on `kodecs_nvenc::Encoder` and publishes a `kodecs-nvenc` release past `0.5.0`. Check with `cargo info kodecs-nvenc`.

## Closes

- [#13127](https://github.com/moq-dev/moq/issues/13127)

## Related

- [NVENC AV1 encoding and shared Codec::Av1 surface](/quest/parked/av1-encode/nvenc.md) - also needs a capability query from [moq-dev/kodecs#442](https://github.com/moq-dev/kodecs/issues/442)
- [Adopt kodecs-nvenc's safe one-call encoder API](/quest/0.22.x/kodecs-apis/nvenc.md) - replaces `cuda_driver_present()` with `kodecs-nvenc`'s fallible loader
