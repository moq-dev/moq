# [M] Add kodecs-h264 software H.264 encode and decode backend to moq-video

## Goal

`rs/moq-video` supports pure-Rust software H.264 decoding (High profile) and
encoding (Constrained Baseline with P-frames, rate control, and in-place live
bitrate retuning without rebuilding the encoder or forcing an IDR) via
`kodecs-h264` (the first published release providing in-place bitrate retuning,
already a default workspace dependency), enabled by default without requiring
the opt-in `openh264` C++ feature, so the default Nix `moq` binary
(`nix build .#moq`) encodes and decodes adaptive H.264 out of the box on
GPU-less hosts such as `azure-x64`.

Non-goals: removing the existing opt-in `openh264` feature (keep it intact for
existing callers and `test/video-quality` comparisons) or changing hardware
encoder/decoder preference order (hardware backends stay preferred when
available).

## Plan

Decided 2026-12-17 (maintainer, `/quest-plan` on
[media-transport-bench](/quest/0.22.x/media-transport-bench/README.md)): ✅ use
`moq-dev/kodecs`'s pure-Rust `kodecs-h264` for default software H.264 encode
and decode in `rs/moq-video` instead of enabling `openh264` in
`nix/overlay.nix` or shipping a `moq-openh264` flake output, gated on an
upstream `kodecs-h264` release that supports in-place live bitrate retuning
([moq-dev/kodecs#362](https://github.com/moq-dev/kodecs/issues/362)) since
`0.5.0` fixes bitrate for the encoder's lifetime (`MIGRATE.md:13`) and cannot
satisfy `rs/moq-video/src/encode/backend/mod.rs:119-127` (rejected: enabling
`openh264` in Nix `moq` or adding a `moq-openh264` flake package; adopting
`0.5.0` without live retuning).

Implementation steps:

- Bump `kodecs-h264` in root `Cargo.toml` to the first published release that
  supports in-place live bitrate retuning (enabling its `decode` and `encode`
  features in `rs/moq-video/Cargo.toml`) and refresh `rs/Cargo.nix`.
- Implement the `kodecs-h264` software decoder backend under
  `rs/moq-video/src/decode/backend/` (progressive 8-bit 4:2:0 up to High
  profile, low-latency frame emission, matching `moq-video`'s existing
  conformance and reorder expectations).
- Implement the `kodecs-h264` software encoder backend under
  `rs/moq-video/src/encode/backend/` (Constrained Baseline, Annex B output with
  in-band SPS/PPS on keyframes, wiring `set_bitrate` to `kodecs-h264`'s
  in-place retuning so `bandwidth::Allocator` rate drops and recoveries work
  without rebuilding the encoder or forcing an IDR).
- Register `kodecs-h264` in `moq-video`'s default software fallback table
  (selected when no hardware backend opens or when `--software` is passed),
  keeping hardware backends preferred by default and preserving existing
  `openh264` tests behind the `openh264` feature.
- Verify encode→decode round-trip and live bitrate drop/recovery tests in
  `rs/moq-video` pass with default features (no `openh264`), and verify
  `nix build .#moq` builds cleanly without adding `openh264` to
  `nix/overlay.nix`.

Public API: additive software H.264 backend in `moq-video` (no breaking API
changes). Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#362](https://github.com/moq-dev/kodecs/issues/362) - publish a `kodecs-h264` release whose encoder can lower and restore target bitrate in place without rebuilding the encoder or forcing an IDR (`0.5.0` fixes bitrate for the encoder's lifetime). Check: `gh issue view 362 --repo moq-dev/kodecs --json state` is `CLOSED` and the release carrying in-place bitrate retuning is published on crates.io (`cargo info kodecs-h264`).

## Related

- [moq-dev/bench#4](https://github.com/moq-dev/bench/issues/4) - native MoQ benchmark adapters running on GPU-less `azure-x64`
