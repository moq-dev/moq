# [M] Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims

## Goal

Retire the remaining Rust hardware/OS driver wrapper crates (`cpal`, `ash`, `cudarc`, `objc2*`, `block2`, `dispatch2`, `windows`, `ashpd`, `libloading`) in `rs/moq-audio` and `rs/moq-video` by calling platform audio/GPU/camera/window APIs (ALSA/PipeWire via `kodecs-{alsa,pipewire}`, CoreAudio/ScreenCaptureKit/VideoToolbox/Metal, WASAPI/MediaFoundation/D3D11, VA-API/NVENC/V4L2/Vulkan Video via `kodecs-*`, Android AAudio/Camera2/MediaCodec) directly from native Rattle via typed `[foreign]` C/ObjC/COM shims and runtime `dlopen`/`dlsym` (`kixel-ai/rattle#239`–`#241`, `kixel-ai/snek#932`, `#959`), while still publishing `moq-audio` and `moq-video` to `crates.io` via `snek`/`mir2rs`.

Non-goals: duplicating hardware codecs already owned by `moq-dev/kodecs` (consume `kodecs-*` directly); adding compile-time C SDK headers or FFmpeg dependencies; claiming Rattle MIR proofs cover external OS/GPU driver libraries.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace Rust hardware/OS FFI crates in `moq-audio` and `moq-video` with thin native Rattle `[foreign]` + runtime `dlopen`/`dlsym` bindings once `kixel-ai/rattle#239`–`#241` and `kixel-ai/snek#932`/`#959` land, so `moq-cli` and `moq-ffi` drop Rust completely even with capture, hardware encode/decode, and playback enabled (rejected: leaving `rs/moq-audio` and `rs/moq-video` hardware shells permanently in Rust).

### Steps

1. **Audio device `[foreign]` shims (`rattle/moq_audio_io`):**
   - Wire Linux audio directly onto `moq-dev/kodecs`'s native-Rattle `kodecs-alsa` and `kodecs-pipewire` (`[external]` Rattle deps).
   - Replace `cpal` and `objc2-*` Rust wrappers on macOS/iOS (CoreAudio/ScreenCaptureKit), Windows (WASAPI), and Android (AAudio) with minimal, audited C/ObjC/COM `[foreign]` shims + runtime `dlopen`/`dlsym` (`kixel-ai/rattle#240`, `#241`, `kixel-ai/snek#959`) feeding `rattle/moq_audio_core`'s lock-free ring.
2. **Video GPU/capture/render `[foreign]` shims (`rattle/moq_video_io`):**
   - Consume `kodecs-{nvenc,vaapi,v4l,vkvideo,videotoolbox,mediafoundation,mediacodec}` directly from Rattle, and replace remaining `ash`, `cudarc`, `objc2*`, `ashpd`, and `libloading` Rust capture/render shells with thin `[foreign]` runtime-loaded C/ObjC/COM shims.
3. **Materialized `crates.io` support & cross-platform verification:**
   - Use `kixel-ai/snek#932` (`mir2rs` `[foreign]`/`extern "C"`/`extern "system"` platform-gated shims in materialized packages) so `crates.io` `moq-audio` and `moq-video` continue building offline without `snek`.
   - Document the proven (Rattle MIR core) vs tested (OS/GPU/audio foreign driver shims) boundary, and verify on native Linux (VA-API/NVENC/PipeWire), macOS (VideoToolbox/CoreAudio), Windows (MediaFoundation/D3D11/WASAPI), and Android (`platform.yml`).

Public API: none (published `crates.io` crates continue via `mir2rs`). Wire: none.

## Role

- advice - native Rattle C/ObjC/COM foreign shims and cross-platform hardware verification

## Waiting

- kixel-ai/rattle: land `extern "C" fn` callbacks (`#239`), C FFI primitives (`union`, `extern "system"`, fn-ptrs, volatile, `#240`), and multi-OS `#[cfg(target_os)]` / `ioctl` / `mmap` / `dlopen` (`#241`). Check that `#239`, `#240`, and `#241` are closed and pinned in `snek.toml`.
- kixel-ai/snek: land `mir2rs` `[foreign]` / platform-gated shims in materialized packages (`#932`) and hosted `dlopen`/`dlsym` (`#959`). Check that `#932` and `#959` are closed and published in the pinned `snek` release.

## Related

- [Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle](/quest/0.24/rattle-media/README.md) - `0.24` pure Rattle audio/video cores that these shims drive

## Hosts

- linux - VA-API/NVENC/PipeWire/V4L2 verification and proving
- macos - CoreAudio/ScreenCaptureKit/VideoToolbox/Metal verification
- windows - WASAPI/MediaFoundation/D3D11 verification
