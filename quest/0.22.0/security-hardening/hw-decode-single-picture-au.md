# [S] Bound VA-API and NVDEC to one decoded picture per access unit

## Goal

VA-API and NVDEC return at most one decoded picture per access unit and count each extra picture as lost (matching `KodecsH264` in [moq-dev/moq#14197](https://github.com/moq-dev/moq/pull/14197)), on `kodecs` releases that bound pictures per decode call before `moq-video` allocates or downloads them.

Non-goals: changing `moq-video` public APIs or wire formats, duplicating upstream `kodecs-vaapi` / `kodecs-nvenc` per-call bounds in `moq-video` before those crates publish them, or changing V4L2 / MediaCodec backends (out of scope for [#14196](https://github.com/moq-dev/moq/issues/14196)).

## Plan

`KodecsH264` already bounds each access unit to one picture via `emitted: VecDeque<u64>` in `rs/moq-video/src/decode/backend/kodecs_h264.rs` (`KodecsH264::collect`, `KodecsH264::decode`, and `KodecsH264::flush`). Neither `Vaapi` nor `Nvdec` does:

- `Vaapi::exported` (DMA-BUF output) and `Vaapi::downloaded` / `Vaapi::convert` (CPU readback, also reached from `Vaapi::stop_exporting`) in `rs/moq-video/src/decode/backend/vaapi.rs` queue every picture returned by `kodecs-vaapi`.
- `Nvdec::collect` in `rs/moq-video/src/decode/backend/nvdec.rs` queues every picture returned by `kodecs-nvenc`'s `decoder.receive()`.
- Both `Vaapi` and `Nvdec` inherit the default `Backend::lost` (`0`, in `rs/moq-video/src/decode/backend/mod.rs`) and do not count dropped extra pictures.

Steps once the upstream `kodecs` releases publish:

1. **Bump `kodecs` crates**: bump `kodecs-vaapi` (from `0.7.1`) and `kodecs-nvenc` (from `0.6.0`) in `Cargo.toml` / `Cargo.lock` (and regenerate `rs/Cargo.nix` if needed) to the published releases containing the per-call decode bounds and `redundant_pic_cnt` skipping.
2. **Share single-picture-per-AU tracking in `Submitted`**:
   - Move the `emitted` key tracking from `rs/moq-video/src/decode/backend/kodecs_h264.rs` into shared `Submitted` (`rs/moq-video/src/decode/backend/submitted.rs`), bounded alongside `REMEMBERED` (`64`), clearing a key on reuse in `Submitted::remember` and clearing the queue in `Submitted::clear`.
   - Apply it across `kodecs_h264`, `vaapi` (both CPU readback in `Vaapi::convert` and DMA-BUF output in `Vaapi::exported`, dropping extra `ExportedFrame`s before adopting them so their surfaces return to the pool), and `nvdec` (`Nvdec::collect`), including late extras emitted on later `decode` calls or during `flush`.
   - Confirm what timestamp `kodecs_nvenc::decode::Decoder::receive` returns for a second picture in one packet: if NVIDIA's parser extrapolates a new timestamp instead of reusing the packet's key, drop pictures that name no submitted unit rather than queuing them as unmatched.
   - Add `lost` tracking and `Backend::lost` overrides to `Vaapi` and `Nvdec` so each dropped extra picture increments `lost` without double-counting in `Submitted::undecoded`. If [Count concealed pictures as lost in NVDEC and Media Foundation decoders](/quest/0.24/video-concealed-picture-loss.md) lands first or later, `Nvdec::lost` must sum both sources.
3. **Tests and hardware validation**:
   - Add unit tests in `rs/moq-video/src/decode/backend/submitted/test.rs` covering duplicate-key detection, key reuse, flush/clear reset, and `undecoded` accounting.
   - Cover H.264, H.265 (noting VA-API H.265 starts a new picture on `first_slice_segment_in_pic_flag` too), B-frame reordering, interlaced NVDEC (verifying single-picture-per-AU behavior against deinterlacing output), and AV1.
   - Validate NVDEC on an NVIDIA host (`just rs nvidia`, covering `rs/moq-video/src/decode/backend/nvdec/nvidia.rs`) and VA-API on a VA-API host (`just rs gpu`, covering `rs/moq-video/src/decode/backend/vaapi/vaapi_gpu.rs`).

Public API: none. Wire: none.

## Hosts

- linux - VA-API and NVDEC backends are Linux-only and hardware validation requires an NVIDIA GPU (`just rs nvidia`) and a VA-API GPU (`just rs gpu`)

## Waiting

- moq-dev/kodecs: release `kodecs-vaapi` and `kodecs-nvenc` containing `quest/m1/hw-decode-bounds-and-missing-refs.md` (approved in https://github.com/moq-dev/kodecs/pull/585: VA-API <= 32 pictures/call, NVDEC <= 16 decode / `surfaces + 2` display callbacks per parse), plus `redundant_pic_cnt` skipping in `kodecs-vaapi` so legal redundant H.264 slices are not treated as new pictures (check crates.io for the published releases, confirm `quest/m1/hw-decode-bounds-and-missing-refs.md` is gone from `moq-dev/kodecs`'s `main`, and verify `kodecs-vaapi` skips `redundant_pic_cnt > 0` slices before unblocking).

## Closes

- [#14196](https://github.com/moq-dev/moq/issues/14196)

## Related

- [Adopt kodecs-vaapi async submit/receive rings in moq-video](/quest/0.24/kodecs-async-ring/vaapi.md) - touches VA-API decode in `rs/moq-video/src/decode/backend/vaapi.rs` on a later breaking `kodecs-vaapi` release
- [Adopt kodecs-nvenc async submit/receive rings in moq-video](/quest/0.24/kodecs-async-ring/nvenc.md) - touches NVDEC decode in `rs/moq-video/src/decode/backend/nvdec.rs` on a later breaking `kodecs-nvenc` release
- [Count concealed pictures as lost in NVDEC and Media Foundation decoders](/quest/0.24/video-concealed-picture-loss.md) - also bumps `kodecs-nvenc` and adds `Nvdec::lost`; `Nvdec::lost` must sum both extra-picture and concealed-picture drops
