# [M] Count concealed pictures as lost in NVDEC and Media Foundation decoders

## Goal

`moq_video::decode::Decoder::lost` drops and counts pictures that NVDEC (`cuvidGetDecodeStatus`) and Media Foundation (`MFSampleExtension_FrameCorruption`) flag as damaged or concealed, so `moq-transcode` aborts damaged groups on both hardware backends instead of finishing them as whole, with zero false positives on clean, mid-stream join, and open-GOP hardware streams, `"mediafoundation"` added to `a_lost_picture_is_never_silent`, and `"nvdec"` covered by a matching `mod nvidia` conformance test run via `just rs nvidia`.

Non-goals: AV1 decode-status reporting on NVDEC (NVIDIA documents `cuvidGetDecodeStatus` for H.264/HEVC/JPEG on Maxwell+ only), splitting NVDEC and Media Foundation into separate quests, or changing `Decoder::lost`'s public signature.

## Plan

Imported 2026-12-22 from [#13196](https://github.com/moq-dev/moq/issues/13196).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13196](https://github.com/moq-dev/moq/issues/13196)): ✅ plan as one `[M]` quest covering both NVDEC (`cuvidGetDecodeStatus` loaded locally like `reconfigure_fn` in `nvdec.rs`, queried after mapping in `map_frame`; H.264/HEVC/JPEG on Maxwell+ only, non-goal: AV1 on NVDEC) and Media Foundation (`MFSampleExtension_FrameCorruption` in `process_output`), treating "not supported" as no report and verifying zero false positives on clean, mid-stream join, and open-GOP hardware streams before adding each backend to `a_lost_picture_is_never_silent` (rejected: splitting into two separate quests; closing [#13196](https://github.com/moq-dev/moq/issues/13196)).

Verified locations on `origin/main` (`792f1317d2`) and open prerequisite [#13191](https://github.com/moq-dev/moq/pull/13191):

- `rs/moq-video/src/decode/backend/nvdec.rs`:
  - `reconfigure_fn` (lines 222-238): loads optional `libnvcuvid.so.1` / `libnvcuvid.so` symbols via `libloading` and caches them in a `OnceLock`.
  - `Nvdec::parse` (lines 451-460): loops over displayed pictures, calls `self.state.map_frame(disp)?`, restores the timestamp from `self.submitted`, and pushes `super::Picture` to `self.ready`.
  - `map_frame` (lines 680-738): maps a decoded picture via `cuvidMapVideoFrame`, copies it device-to-device on `self.stream`, synchronizes, and unmaps via `cuvidUnmapVideoFrame`.
  - `Cargo.lock`: uses `kodecs-nvenc` `0.5.0`, whose `cuvid` table does not load `cuvidGetDecodeStatus`.
- `rs/moq-video/src/decode/backend/mediafoundation.rs`:
  - Imports (line 44): imports sample extension GUIDs (`MFSampleExtension_Discontinuity`, `MFSampleExtension_Interlaced`) from `windows::Win32::Media::MediaFoundation`.
  - `process_output` (lines 335-383): reads `MFSampleExtension_Interlaced` on each output `IMFSample` (`line 367`) and pushes `super::Picture` to `self.ready`.
- `rs/moq-video/src/decode/conformance.rs`:
  - `CANDIDATES` (lines 138-151): includes `"mediafoundation"` on Windows (`line 144`) but intentionally omits `"nvdec"`.
  - `mod nvidia` (lines 697-722): runs all NVDEC conformance checks as `#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]` tests.
- [#13191](https://github.com/moq-dev/moq/pull/13191) (still open) adds `Decoder::lost(&self) -> u64` (`rs/moq-video/src/decode/decoder.rs`, documented as "Pictures dropped by calls that still succeeded"), `Backend::lost(&self) -> u64` (`rs/moq-video/src/decode/backend/mod.rs`), `open_gop_64x64_pattern_29f.h264`, and `a_lost_picture_is_never_silent` (`rs/moq-video/src/decode/conformance.rs`), which asserts `out < units.len()` and `out + refused + lost == units.len()` over `decoders()` (currently restricted to `openh264`, `kodecs-h264`, and `videotoolbox`).

Implementation steps:

1. **NVDEC (`rs/moq-video/src/decode/backend/nvdec.rs`)**:
   - Load `cuvidGetDecodeStatus` locally using the same `OnceLock` + `libloading` pattern as `reconfigure_fn` (no upstream `kodecs-nvenc` bump required; return `None` if the symbol is absent).
   - Define the minimal C ABI `CUVIDGETDECODESTATUS` struct and status constants (`cuvidDecodeStatus_Error`, `cuvidDecodeStatus_Error_Concealed`, etc.) matching NVIDIA's `cuviddec.h`.
   - Query `cuvidGetDecodeStatus(decoder.cuvid.handle, disp.picture_index, &mut status)` in `map_frame` right after `cuvidMapVideoFrame` / synchronize (for supported codecs: H.264/HEVC; skip AV1, or treat `CUDA_ERROR_NOT_SUPPORTED` / missing symbol as no report without failing decode).
   - When `decodeStatus` reports `Error` or `Error_Concealed`, **drop** the concealed picture instead of pushing it to `self.ready` (still unmapping the cuvid surface and consuming its `self.submitted` timestamp entry) and increment a cumulative monotonic `lost: u64` counter (never reset across recovery or flush). This matches `Decoder::lost`'s documented contract ("Pictures dropped by calls that still succeeded"), avoids emitting corrupt frames, and satisfies `out + refused + lost == units.len()`. Also count any silently discarded AUs if NVDEC drops a picture without firing a display callback.
   - Expose `lost(&self) -> u64` on the NVDEC `Backend` impl.
2. **Media Foundation (`rs/moq-video/src/decode/backend/mediafoundation.rs`)**:
   - In `process_output`, query `sample.GetUINT32(&MFSampleExtension_FrameCorruption)` on each returned `IMFSample` before converting it to a surface (treating absent attribute / `MF_E_ATTRIBUTENOTFOUND` / unsupported as `0`, i.e., no report).
   - When `MFSampleExtension_FrameCorruption` is nonzero, consume its timestamp via `self.take_timestamp(sample_time)`, **drop** the corrupt sample instead of pushing `super::Picture` to `self.ready`, and increment a cumulative monotonic `lost: u64` counter (also verifying whether MF drops damaged AUs silently without emitting a sample and counting them so `out + refused + lost == units.len()` holds).
   - Expose `lost(&self) -> u64` on the Media Foundation `Backend` impl.
3. **Hardware verification and conformance tests (`rs/moq-video/src/decode/conformance.rs`)**:
   - Extract a shared helper from `a_lost_picture_is_never_silent` (and clean / mid-stream join / open-GOP loss checks) so both `CANDIDATES`-driven backends and `mod nvidia` run the exact same assertions.
   - Run real-hardware checks on `nixos` (RTX 3070 Ti, NVDEC) and `windows` (RTX 5060 Ti, Media Foundation) against:
     - clean H.264/HEVC streams (including B-frames);
     - mid-stream join;
     - the open-GOP fixture (`rs/moq-video/src/decode/test_data/open_gop_64x64_pattern_29f.h264`).
   - Confirm zero false positives (`lost() == 0` on clean streams, clean recovery, and valid join/open-GOP output) on each driver before adding `"mediafoundation"` to `a_lost_picture_is_never_silent`'s exact-count list and adding an `#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]` test in `mod nvidia` running those damage, clean, mid-stream join, and open-GOP checks on `"nvdec"`.
   - Note any driver-specific quirk observed on real hardware directly in code comments and PR `## Validation`.

Verification:

- On `nixos` (SSH for NVIDIA/NVDEC checks): run `just rs nvidia` and verify the new `mod nvidia` test covers clean streams, mid-stream join, open-GOP, and damaged streams on `"nvdec"` (failing without `cuvidGetDecodeStatus`, passing with it).
- On `windows`: run `moq-video` conformance tests including `a_lost_picture_is_never_silent` and open-GOP / mid-stream join checks on `"mediafoundation"` (failing without `MFSampleExtension_FrameCorruption`, passing with it).
- Run `just check`.

Public API: none (implements existing `Decoder::lost` on NVDEC and Media Foundation). Wire: none.

## Hosts

- linux - NVIDIA GPU on `nixos` (RTX 3070 Ti) for NVDEC `cuvidGetDecodeStatus` verification
- windows - RTX 5060 Ti hardware verification for Media Foundation `MFSampleExtension_FrameCorruption`

## Waiting

- moq-dev/moq: [moq-dev/moq#13191](https://github.com/moq-dev/moq/pull/13191) to merge (adds `Decoder::lost`, `open_gop_64x64_pattern_29f.h264`, and `a_lost_picture_is_never_silent` in `rs/moq-video/src/decode/conformance.rs`)

## Closes

- [#13196](https://github.com/moq-dev/moq/issues/13196)
