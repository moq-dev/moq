# [S] Fix Vulkan H.265 SPS inter transform hierarchy depth on AMD RADV

## Goal

Reproduce AMD RADV H.265 P-picture corruption in `moq-video`'s Vulkan encoder with a textured, moving pixel-accuracy test, update `max_transform_hierarchy_depth_inter` from `2` to `3` (keeping `max_transform_hierarchy_depth_intra` at `2`), and verify decoded pixels pass across resolutions, live bitrate changes, and forced keyframe cuts on AMD RADV.

Non-goals: migrating `moq-video` onto `kodecs-vkvideo` (unpublished, tracked in [moq-dev/kodecs#932](https://github.com/moq-dev/kodecs/pull/932)), expanding Vulkan Video support beyond Linux RADV (`rs/moq-video/src/encode/backend/vulkan/mod.rs:1`), or changing `moq-video`'s public API or wire format.

## Plan

Decided 2026-12-30 (triage, `/quest-import` [#15063](https://github.com/moq-dev/moq/issues/15063)): ✅ plan `[S]` in `quest/0.22.0/video-vulkan-h265-sps-depth.md` to reproduce on AMD RADV hardware with a failing-before-fix pixel-accuracy test and update `max_transform_hierarchy_depth_inter` from `2` to `3` (rejected: waiting indefinitely for unpublished `kodecs-vkvideo` in `moq-dev/kodecs#932`; changing `2 -> 3` blindly without reproducing and locking in an AMD RADV pixel-accuracy regression test; filing in `quest/0/` since `vulkan-video` is an opt-in Cargo feature).

### Traced baseline

- **Opt-in feature and RADV scope**: `rs/moq-video/Cargo.toml:98` defines `vulkan-video = ["dep:ash", "dep:bytemuck"]` as an opt-in feature, and `rs/moq-video/src/encode/backend/vulkan/mod.rs:1` scopes the backend to Linux Vulkan Video encoding of external RGBA/BGRA surfaces on RADV.
- **H.265 SPS parameters**: `rs/moq-video/src/encode/backend/vulkan/session.rs:150` calls `codec_limits.parameters(&mut session, config)?` during session creation. In `rs/moq-video/src/encode/backend/vulkan/codec.rs:144-208`, `Limits::parameters` builds `StdVideoH265SequenceParameterSet` with `log2_diff_max_min_luma_coding_block_size: 3` (`:176`), `log2_diff_max_min_luma_transform_block_size: 3` (`:177`), `max_transform_hierarchy_depth_inter: 2` (`:178`), and `max_transform_hierarchy_depth_intra: 2` (`:179`), then queries the driver-written headers via `write_std_sps(true)` (`:199`).
- **No Vulkan KHR capability query**: `Limits::H265` (`rs/moq-video/src/encode/backend/vulkan/codec.rs:46-83`) queries `vk::VideoEncodeH265CapabilitiesKHR`, which exposes `ctb_sizes` and `transform_block_sizes` but has no field for `max_transform_hierarchy_depth_inter` or `max_transform_hierarchy_depth_intra`. On AMD RADV (Mesa 26.3.2, RX 9070), the encoder always codes P pictures at inter depth `3` / intra depth `2` while echoing the application's SPS depth verbatim, causing CABAC desynchronization on textured/moving P pictures (`~20 dB` noise and intermittent `cu_qp_delta` out-of-range errors in FFmpeg) as measured in [moq-dev/kodecs#932](https://github.com/moq-dev/kodecs/pull/932).
- **Existing hardware test gap and GPU runner filter**: `rs/moq-video/src/frame/vulkan_test.rs:539-676` (`radv_encodes_a_native_bgra_slot_at_two_sizes`, paired with the `decode_rgb` FFmpeg helper at `:679-723`) only feeds small (`320x192` and `166x98`) flat 4-quadrant solid-color blocks and samples one center pixel per quadrant (`:664-674`), so RADV never exercises deep inter transform splits and passes by luck. In addition, `sh/rs/gpu.sh:75-77` selects AMD (`0x1002`) Vulkan tests via an explicit nextest filter naming `radv_encodes_a_native_bgra_slot_at_two_sizes` and `radv_exporter_prefers_vulkan_to_vaapi`, so any new `#[ignore]` test must be added to that filter to run under `just rs gpu`.

### Approach

1. **Reproduce the failure first on AMD RADV (`rs/moq-video/src/frame/vulkan_test.rs`, `sh/rs/gpu.sh:75-77`)**:
   - Add an AMD RADV H.265 pixel-accuracy regression test alongside `radv_encodes_a_native_bgra_slot_at_two_sizes` (`#[cfg(feature = "vulkan-video")]`, `#[ignore = "...; run just rs gpu"]`) using a deterministic textured, moving synthetic BGRA scene (high-frequency spatial detail plus frame-to-frame translation, not flat solid blocks) over enough P pictures per GOP (for example, 12-20 frames) at realistic coded sizes (e.g. `640x360` and `1280x720`, plus a non-aligned cropped size), exercising a live `set_bitrate` change and a forced `cut()` keyframe boundary.
   - Add the new test to the `0x1002` nextest filter in `sh/rs/gpu.sh:75-77` so `just rs gpu` executes it during both reproduction and ongoing GPU runs.
   - Decode the emitted H.265 Annex-B stream through `decode_rgb` (`ffmpeg -xerror`) and assert whole-frame pixel accuracy (PSNR / mean-squared error well above CABAC-corruption noise, e.g. PSNR >= 30 dB on every I and P picture, plus zero decoder errors).
   - Run the new test against `max_transform_hierarchy_depth_inter: 2` on an AMD RADV GPU host (`just rs gpu`) as a negative control and record the failing PSNR / FFmpeg diagnostic (confirming the test catches the bug before fixing it). Also inspect the emitted SPS bits (e.g. via `ffprobe` or parser) to verify RADV echoed the submitted values.
2. **Fix the H.265 SPS inter depth (`rs/moq-video/src/encode/backend/vulkan/codec.rs:178-179`)**:
   - Change `max_transform_hierarchy_depth_inter` from `2` to `3`, keeping `max_transform_hierarchy_depth_intra` at `2`.
   - Add a concise inline comment next to lines `178-179` explaining that `VkVideoEncodeH265CapabilitiesKHR` exposes no transform-hierarchy-depth capability query, RADV encodes P pictures at inter depth `3` / intra depth `2` while echoing the application's SPS verbatim, and `3/2` is RADV-verified (matching `rs/moq-video/src/encode/backend/vulkan/mod.rs:1`'s Linux RADV scope).
3. **Verify on AMD RADV**:
   - Re-run `just rs gpu` on the AMD RADV host so both `radv_encodes_a_native_bgra_slot_at_two_sizes` and the new textured-motion H.265 pixel-accuracy test pass across resolutions, bitrate changes, and forced keyframe cuts.
   - Run `just check` and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - `vulkan-video` is Linux-only and reproducing and verifying the fix requires an AMD RADV GPU host (`just rs gpu`)

## Closes

- [#15063](https://github.com/moq-dev/moq/issues/15063)

## Related

- [moq-dev/kodecs#932](https://github.com/moq-dev/kodecs/pull/932) - `kodecs-vkvideo` PR that first measured the RADV `3/2` inter/intra transform hierarchy depth contract and is the future migration target once published
