# [M] Adopt kodecs-nvenc 0.6's safe NVDEC decoder in moq-video

## Goal

`moq-video`'s NVDEC backend (`rs/moq-video/src/decode/backend/nvdec.rs`) decodes H.264, H.265, and AV1 through `kodecs_nvenc::decode::Decoder` from `kodecs-nvenc` 0.6.0, deleting the raw `cuvid` bindings/callbacks, raw `CUvideoparser`/`CUvideodecoder` lifecycle, and `libloading` `libcuda` probe, and fixing [#13292](https://github.com/moq-dev/moq/issues/13292) so pictures held across a sequence size change keep their own size and pixels, while preserving `moq-video`'s public API and zero-copy NVDEC-to-NVENC CUDA transcode path.

Non-goals: wiring `kodecs_nvenc::decode::Pool` (decoder pooling moved to `0.23` in [transcode-warm-pool](/quest/0.23/transcode-warm-pool.md)), adding `cuvidGetDecodeStatus` concealed-picture reporting (tracked in [video-concealed-picture-loss](/quest/0.24/video-concealed-picture-loss.md)), or changing `moq-video`'s public API.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [#13292](https://github.com/moq-dev/moq/issues/13292)): ✅ migrate `moq-video`'s NVDEC backend onto `kodecs_nvenc::decode::Decoder` from `kodecs-nvenc` 0.6.0 (already locked on `main` via [moq-dev/moq#13422](https://github.com/moq-dev/moq/pull/13422)) rather than patching the raw `cuvid` display callback in place, and drop the NVDEC `kodecs_*::sys` exemption in [kodecs-apis/README.md](/quest/0.22.x/kodecs-apis/README.md) (rejected: patching `nvdec.rs`'s raw `cuvid` backend and keeping raw `sys` calls).

Verified on `origin/main`:
- `Cargo.lock` already locks `kodecs-nvenc` `0.6.0` (which ships `kodecs_nvenc::decode::Decoder` from [moq-dev/kodecs#472](https://github.com/moq-dev/kodecs/pull/472), already adopted on the encode side in [moq-dev/moq#13422](https://github.com/moq-dev/moq/pull/13422)). No crate version bump is needed.
- `kodecs_nvenc::decode::Decoder` supports `Codec::{H264, H265, Av1}`, `Config::scale` (hardware scaling), `Config::deinterlace` (`Auto`/`Off`/`Always`), `Config::size` (up-front GPU range check), caps/decoder reuse across `flush()` and unchanged sequence headers, and copies each displayed picture out into a recycled `kodecs_nvenc::cuda::Buffer` inside the display callback before any subsequent sequence header replaces or reconfigures the hardware decoder.
- `!Send` threading check: `kodecs_nvenc::decode::Decoder` is `!Send` (pictures are `Send + Sync`). In `rs/moq-video/src/decode/backend/mod.rs` and `rs/moq-video/src/decode/sink.rs:7`, `Backend` is already `!Send` (the synchronous `Decoder` inherits `!Send` and `decode::Sink` runs it on a dedicated worker thread), so `!Send` fits without extra wrappers.
- `rs/moq-video/src/decode/backend/nvdec.rs` currently uses `kodecs_nvenc::cuvid`, `kodecs_nvenc::sys::{cuviddec, nvcuvid}`, and `libloading::Library::new` (`driver_libs_present`, line 669), and queues `CUVIDPARSERDISPINFO` for post-parse mapping (which maps held pictures from the replaced decoder across a sequence size change).
- `rs/moq-video/Cargo.toml:61,272`: `libloading` is only used by `nvdec.rs:669`; `kodecs_nvenc::cuda::open` already probes `libcuda` without panicking.
- `rs/moq-video/src/decode/test_data/` already carries both repro fixtures from `#13292`: `bframes_64x64_pattern_30f.h264` and `seq_100x66_pattern_5f.h264`.

Steps:
1. **Migrate `rs/moq-video/src/decode/backend/nvdec.rs` onto `kodecs_nvenc::decode::Decoder`**:
   - Open CUDA via `kodecs_nvenc::cuda::open(ordinal)` (matching `rs/moq-video/src/encode/backend/nvenc.rs:324`) and drop `driver_libs_present()` plus the now-unused `libloading` dependency from `rs/moq-video/Cargo.toml` (updating `Cargo.lock` and `rs/Cargo.nix` if needed).
   - Build `kodecs_nvenc::decode::Config` from `Stream` (`Codec::H264`/`H265`/`Av1`, `stream.size`, `stream.interlaced`) and `super::Config` (`scale_hint`, `deinterlace`), leaving `pool: None` (pooling is deferred to `0.23`).
   - Map `kodecs_nvenc::decode::Error` cleanly: `Error::Unsupported` to `crate::Error::UnsupportedCodec` (preserving `select()` refusal vs fault semantics in `the_gpu_refuses_what_it_cannot_decode`), `Error::Ended` to `crate::Error::CodecGone`, and `Error::Cuda` to `crate::Error::codec(...)`.
   - Keep `Submitted` timestamp and loss tracking aligned with `Decoder::flush` (`rs/moq-video/src/decode/decoder.rs:389`, which calls `self.backend.undecoded()` immediately after `self.backend.flush()`, before callers call `receive()`): in both `decode()` and `flush()`, drain all ready pictures from `kodecs_nvenc::decode::Decoder::receive()`, restore each picture's exact `Timestamp` via `self.submitted.restore(pic.timestamp)`, and push `super::Picture` into `Nvdec`'s own `ready: VecDeque<super::Picture>` before `flush()` calls `self.submitted.clear()`. Have `Backend::receive()` pop from `self.ready`. Clearing `self.submitted` before draining flushed B-frames would drop their exact timestamps and falsely count them as `undecoded`.
   - Keep NVDEC-to-NVENC zero-copy in `rs/moq-video/src/frame/cuda.rs`: wrap `kodecs_nvenc::cuda::Buffer` in `cuda::Frame` (for example via an internal buffer enum alongside `Converter`'s pooled buffers, or unified buffer backing) so `Surface::Cuda` frames from NVDEC need no extra device-to-device copy before `cuda::Target::fill`, `copy_to_device`, `resize`, or `download_i420`, and delete `cuda::Frames` if no other caller uses it. Confirm no `kodecs_nvenc` type leaks into `moq-video`'s public API.
2. **Update and add hardware regression tests**:
   - In `rs/moq-video/src/decode/backend/nvdec/nvidia.rs`, update `nvdec_decodes_after_a_flush` to drop its raw `decoder.state.api` `counting_caps` hook while keeping multi-group flush/recovery verification (caps caching across flushes is tested in `kodecs-nvenc`).
   - Add an `#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]` regression test in `rs/moq-video/src/decode/backend/nvdec/nvidia.rs` decoding `bframes_64x64_pattern_30f.h264` followed by `seq_100x66_pattern_5f.h264` through one NVDEC decoder and asserting that all 35 decoded pictures match decoding each stream alone in both dimensions and pixels (catching pictures 28 and 29 held across the 64x64 to 100x66 change).
   - Keep `missing_driver_errors_instead_of_panicking` passing on GPU-less hosts.
3. **Verify**:
   - On `nixos` (SSH for NVIDIA RTX 3070 Ti checks): verify the new size-change regression test fails before the migration (pictures 28 and 29 come back 100x66 with mismatched pixels) and passes after, and run `just rs nvidia` covering NVDEC, NVENC, zero-copy transcode, caller-memory copy, and `conformance::nvidia`.
   - Run `just check` (including `just api-diff --deny`).

Public API: none. Wire: none.

## Hosts

- linux - NVIDIA GPU on `nixos` (RTX 3070 Ti) for `just rs nvidia` NVDEC hardware verification

## Closes

- [#13292](https://github.com/moq-dev/moq/issues/13292)

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/moq#13422](https://github.com/moq-dev/moq/pull/13422) - merged NVENC adoption of `kodecs-nvenc` 0.6.0
- [moq-dev/kodecs#472](https://github.com/moq-dev/kodecs/pull/472) - upstream safe NVDEC decoder in `kodecs-nvenc` 0.6.0
- [Re-land transcode warm encoder and decoder pool on 0.23](/quest/0.23/transcode-warm-pool.md) - wires decoder pooling in `0.23`
- [Count concealed pictures as lost in NVDEC and Media Foundation decoders](/quest/0.24/video-concealed-picture-loss.md) - needs upstream `kodecs-nvenc` decode-status support once NVDEC uses `kodecs_nvenc::decode::Decoder`
