# [M] Tone-map HDR (PQ/HLG) and convert BT.2020 primaries to SDR in moq-video render

## Goal

Extend `moq_video::render::Conversion`, `color.wgsl`, and `Renderer` to tone-map HDR transfer functions (`Transfer::Pq`, `Transfer::Hlg`) and convert BT.2020 primaries to BT.709 SDR output, so HDR and wide-gamut streams render accurately into SDR targets instead of appearing washed-out and desaturated.

Non-goals: HDR display/swapchain output (SDR output only), or 10-bit video decoder support (tracked as a separate prerequisite).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14157](https://github.com/moq-dev/moq/issues/14157)):
- ✅ **Schedule in `0.24` (SDR output only), with 10-bit decode support as a separate prerequisite:** on `main`, AV1/VP9 (`rs/moq-video/src/decode/decoder.rs:537-544`), VA-API, and NVDEC decode 8-bit only, while VideoToolbox / Apple (`rs/moq-video/src/decode/backend/videotoolbox.rs:45`, requesting `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`) is the main live case.
- ✅ **Tone-map PQ/HLG HDR transfer functions and convert BT.2020 primaries to BT.709 SDR** in `render::Conversion` / `Renderer`, leaving SDR BT.709/sRGB as a zero-overhead pass-through.

Verified state on `main`:
- `rs/moq-video/src/color.rs:36-90` already defines `Color`, `Matrix`, `Primaries`, `Transfer`, and `Range`, and `moq_video::decode` attaches parsed H.264/H.265 VUI and AV1/VP9 catalog `Color` metadata to decoded surfaces.
- `rs/moq-video/src/render/color.rs:51` exposes `pub fn to_bytes(self) -> [u8; 64]` backed by `uniform: [f32; 16]` (`color.rs:17,84-94`), which has 4 free padding floats (column padding slots at indices 3, 7, 11 and `offset.w` at index 15).
- `rs/moq-video/src/render/color.wgsl:1-16` (`MoqConversion`, `moq_yuv_to_rgb`) and `rs/moq-video/src/render/shader.wgsl:31-33` only apply `color.matrix` and `color.range`, ignoring `color.transfer` and `color.primaries`.

Implementation guidance:
- **Uniform & WGSL contract (`rs/moq-video/src/render/color.rs`, `rs/moq-video/src/render/color.wgsl`)**:
  - Decide whether to pack transfer + primaries selectors into the 4 free padding floats of the existing 64-byte `MoqConversion` uniform (keeping `Conversion::to_bytes() -> [u8; 64]` unchanged) or expand `Conversion::to_bytes()` / `MoqConversion` in `0.24` (`phase = "breaking"`) if carrying a full 3x3 primaries matrix in the uniform is cleaner.
  - Keep SDR BT.709/sRGB as a zero-overhead pass-through after matrix + range conversion.
  - For `Transfer::Pq` (ST 2084) and `Transfer::Hlg` (ARIB STD-B67), apply the EOTF to linear light, convert `Primaries::Bt2020` -> `Primaries::Bt709` via the 3x3 chromaticity matrix, apply highlight-preserving SDR tone-mapping (e.g. BT.2390 or Hable targeting SDR reference white), and encode to SDR transfer.
  - For SDR `Primaries::Bt2020` (and optionally `Smpte170m` / `Bt470bg` -> `Bt709`), apply the linear 3x3 primaries transform so wide-gamut SDR sources do not desaturate.
  - Ensure both `render::Renderer` (`rs/moq-video/src/render/shader.wgsl`) and direct callers of `render::Importer` + `Conversion::WGSL` pick up the behavior automatically through `moq_yuv_to_rgb`.
- **Verification**:
  - Add unit and GPU shader tests verifying that synthetic 100-nit white and saturated BT.2020 primary frames tagged `(Matrix::Bt2020, Primaries::Bt2020, Transfer::Pq)` and `(Matrix::Bt2020, Primaries::Bt2020, Transfer::Hlg)` render near SDR white and mapped BT.709 red rather than milky gray (~0.51 code value), and that SDR BT.709 frames remain bit-exact pass-through.
  - Run `just check`.

Public API: `moq_video::render::Conversion` (`to_bytes()` stays `[u8; 64]` if packed into the 4 free padding floats, or expands in `0.24`) and `Conversion::WGSL` (`MoqConversion` / `moq_yuv_to_rgb`). Wire: none.

## Closes

- [#14157](https://github.com/moq-dev/moq/issues/14157)
