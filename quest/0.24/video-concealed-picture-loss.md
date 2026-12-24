# [M] Count concealed pictures as lost in NVDEC and Media Foundation decoders

## Goal

`moq_video::decode::Decoder::lost` drops and counts pictures that NVDEC (`cuvidGetDecodeStatus`) and Media Foundation (`MFSampleExtension_FrameCorruption`) flag as damaged or concealed, so `moq-transcode` aborts damaged groups on both hardware backends instead of finishing them as whole, with zero false positives on clean, mid-stream join, and open-GOP hardware streams, and both `"mediafoundation"` and `"nvdec"` enforced in `check_losses` without the hardware-concealment escape hatch (`a_lost_picture_is_never_silent` on Windows and `mod nvidia::nvdec_accounts_for_every_access_unit` via `just rs nvidia`).

Non-goals: AV1 decode-status reporting on NVDEC (NVIDIA documents `cuvidGetDecodeStatus` for H.264/HEVC/JPEG on Maxwell+ only), splitting NVDEC and Media Foundation into separate quests, or changing `Decoder::lost`'s public signature.

## Plan

Imported 2026-12-22 from [#13196](https://github.com/moq-dev/moq/issues/13196).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13196](https://github.com/moq-dev/moq/issues/13196)): ✅ plan as one `[M]` quest covering both NVDEC (`cuvidGetDecodeStatus` loaded locally like `reconfigure_fn` in `nvdec.rs`, queried after mapping in `map_frame`; H.264/HEVC/JPEG on Maxwell+ only, non-goal: AV1 on NVDEC) and Media Foundation (`MFSampleExtension_FrameCorruption` in `process_output`), treating "not supported" as no report and verifying zero false positives on clean, mid-stream join, and open-GOP hardware streams before adding each backend to `a_lost_picture_is_never_silent` (rejected: splitting into two separate quests; closing [#13196](https://github.com/moq-dev/moq/issues/13196)).

Verified locations on `origin/main` (refreshed 2026-12-23 after [#13191](https://github.com/moq-dev/moq/pull/13191) and [#13422](https://github.com/moq-dev/moq/pull/13422) merged):

- `rs/moq-video/src/decode/backend/nvdec.rs`:
  - Currently uses raw `kodecs_nvenc::cuvid` / `sys`, but [Adopt kodecs-nvenc 0.6's safe NVDEC decoder in moq-video](/quest/0.22.x/kodecs-apis/nvdec.md) (`0.22.x`, runs ahead of `0.24`) replaces raw `cuvid` calls with `kodecs_nvenc::decode::Decoder` from `kodecs-nvenc` `0.6.0`.
  - `kodecs-nvenc` `0.6.0` binds `cuvidGetDecodeStatus` in `sys::cuviddec`, but does not yet expose decode-status or concealed-picture reporting on `kodecs_nvenc::decode::Decoder` / `Picture`. Once `nvdec.md` lands, `moq-video` will no longer hold the raw `CUvideodecoder` handle, so NVDEC concealed-picture reporting requires adding decode-status support upstream in `moq-dev/kodecs` (`kodecs-nvenc`) first and bumping `kodecs-nvenc` here.
- `rs/moq-video/src/decode/backend/mediafoundation.rs`:
  - Imports (line 44): imports sample extension GUIDs (`MFSampleExtension_Discontinuity`, `MFSampleExtension_Interlaced`) from `windows::Win32::Media::MediaFoundation`.
  - `process_output` (lines 335-383): reads `MFSampleExtension_Interlaced` on each output `IMFSample` (`line 368`) and pushes `super::Picture` to `self.ready`.
- `rs/moq-video/src/decode/conformance.rs`:
  - [#13191](https://github.com/moq-dev/moq/pull/13191) has merged: `Decoder::lost(&self) -> u64`, `Backend::lost(&self) -> u64`, `open_gop_64x64_pattern_29f.h264` (`open_gop`, line 868), `check_losses` / `a_lost_picture_is_never_silent` (line 932), and `mod nvidia::nvdec_accounts_for_every_access_unit` (line 813) are all on `main`.

Implementation steps:

1. **NVDEC (`moq-dev/kodecs` `kodecs-nvenc` + `rs/moq-video/src/decode/backend/nvdec.rs`)**:
   - Once [nvdec](/quest/0.22.x/kodecs-apis/nvdec.md) has migrated `nvdec.rs` onto `kodecs_nvenc::decode::Decoder`, add `cuvidGetDecodeStatus` support upstream in `moq-dev/kodecs` (`kodecs-nvenc`, querying `cuvidGetDecodeStatus` inside `decode::state::State::display` right after `cuvidMapVideoFrame` / synchronize for H.264/HEVC, treating `CUDA_ERROR_NOT_SUPPORTED` / missing symbol / AV1 as no report, dropping pictures flagged `cuvidDecodeStatus_Error` or `cuvidDecodeStatus_Error_Concealed`, and exposing the dropped/lost picture count or outcome on `kodecs_nvenc::decode::Decoder`), then bump `kodecs-nvenc` in `moq-dev/moq` and wire `Nvdec::lost(&self) -> u64` (consuming each dropped picture's `self.submitted` entry and keeping the counter cumulative and monotonic across recovery and flush).
   - If started before `nvdec.md` lands (not expected given milestone order), coordinate with `nvdec.md` so no raw `libloading` / `cuvid` shim is re-introduced only to be deleted.
2. **Media Foundation (`rs/moq-video/src/decode/backend/mediafoundation.rs`)**:
   - In `process_output`, query `sample.GetUINT32(&MFSampleExtension_FrameCorruption)` on each returned `IMFSample` before converting it to a surface (treating absent attribute / `MF_E_ATTRIBUTENOTFOUND` / unsupported as `0`, i.e., no report).
   - When `MFSampleExtension_FrameCorruption` is nonzero, consume its timestamp via `self.take_timestamp(sample_time)`, **drop** the corrupt sample instead of pushing `super::Picture` to `self.ready`, and increment a cumulative monotonic `lost: u64` counter (also verifying whether MF drops damaged AUs silently without emitting a sample and counting them so `out + refused + lost == units.len()` holds).
   - Expose `lost(&self) -> u64` on the Media Foundation `Backend` impl.
3. **Hardware verification and conformance tests (`rs/moq-video/src/decode/conformance.rs`)**:
   - Reuse the existing shared loss helper `check_losses` (line 942), which already runs through `a_lost_picture_is_never_silent` (line 932, already covering `"mediafoundation"` on Windows via `CANDIDATES`) and `mod nvidia::nvdec_accounts_for_every_access_unit` (line 825).
   - Run real-hardware checks on `nixos` (RTX 3070 Ti, NVDEC) and `windows` (RTX 5060 Ti, Media Foundation) against:
     - clean H.264/HEVC streams (including B-frames);
     - mid-stream join;
     - the open-GOP fixture (`rs/moq-video/src/decode/test_data/open_gop_64x64_pattern_29f.h264`).
   - Confirm zero false positives (`lost() == 0` on clean streams, clean recovery, and valid join/open-GOP output) on each driver before tightening the `conceals` exception in `check_losses` (`line 984`) to include `"mediafoundation"` and `"nvdec"` (so `out < units.len()` is enforced for both) and verifying clean/mid-stream-join/open-GOP loss assertions in `nvdec_accounts_for_every_access_unit` and `an_open_gop_loses_only_what_a_backend_cannot_start_at`.
   - Note any driver-specific quirk observed on real hardware directly in code comments and PR `## Validation`.

Verification:

- On `nixos` (SSH for NVIDIA/NVDEC checks): run `just rs nvidia` and verify `mod nvidia::nvdec_accounts_for_every_access_unit` (with the tightened `check_losses` assertion and clean/mid-stream-join/open-GOP checks) fails without `cuvidGetDecodeStatus` and passes with it.
- On `windows`: run `moq-video` conformance tests including `a_lost_picture_is_never_silent` (with the tightened `check_losses` assertion) and open-GOP / mid-stream join checks on `"mediafoundation"` (failing without `MFSampleExtension_FrameCorruption`, passing with it).
- Run `just check`.

Public API: none (implements existing `Decoder::lost` on NVDEC and Media Foundation). Wire: none.

## Hosts

- linux - NVIDIA GPU on `nixos` (RTX 3070 Ti) for NVDEC `cuvidGetDecodeStatus` verification
- windows - RTX 5060 Ti hardware verification for Media Foundation `MFSampleExtension_FrameCorruption`

## Closes

- [#13196](https://github.com/moq-dev/moq/issues/13196)

## Related

- [Adopt kodecs-nvenc 0.6's safe NVDEC decoder in moq-video](/quest/0.22.x/kodecs-apis/nvdec.md) - migrates NVDEC off raw `cuvid`, after which decode-status reporting lives upstream in `kodecs-nvenc`
