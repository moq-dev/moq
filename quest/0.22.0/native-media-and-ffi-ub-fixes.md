# [M] Fix memory safety, UB, and resource leaks in moq-video, moq-audio, moq-ffi, libmoq, and moq-cli

## Goal

Fix the verified `unsafe` undefined behavior, panic-induced abort, handle-lifetime leak, and remote-peer panic bugs across native media and FFI crates ahead of `0.23.0`:

1. **Apple VideoToolbox `Box<Sink>` `noalias` aliasing UB (`rs/moq-video/src/encode/backend/videotoolbox.rs:116-148, 325-375, 536-552`, `decode/backend/videotoolbox.rs:201, 304, 429-430, 517-542`):** Store `sink` as `NonNull<UnsafeCell<Sink>>` allocated via `Box::into_raw(Box::new(UnsafeCell::new(...)))`, access only via raw pointers outside callback invocation, and free in `Drop` strictly after `session.invalidate()`.
2. **Uninitialized C out-param `&mut T` UB & slice validation in `rs/libmoq` (`rs/libmoq/src/{api.rs,video.rs,audio.rs,encoder.rs,ffi.rs}`):**
   - Replace `dst.as_mut()` with null/alignment checks + `dst.write(...)` across all 12 missed enum- and `bool`-containing out-parameter entrypoints (`moq_decode_video_read`, `moq_decode_audio_read`, `moq_origin_announced_info`, `moq_consume_json_window_event`, `moq_session_stats`, `moq_session_snapshot`, `moq_publish_catalog_now`, `moq_publish_demand_wanted`, `moq_publish_track_largest`, `moq_consume_video_properties`, `moq_consume_audio_config`, `moq_video_encoder_receive`).
   - Fix `parse_slice` (`ffi.rs:719-729`), `parse_strings`, `parse_subscription`, `moq_versions`, and `moq_server_fingerprints` to return `&[]` immediately on `size == 0` (even for non-null dangling/unaligned pointers), validate `data.is_aligned()`, and check `size.checked_mul(size_of::<T>()) <= isize::MAX`.
   - Move `moq_origin_create_with` (`api.rs:2383-2392`) inside `ffi::enter` (`catch_unwind`).
   - *(Respects [c-retire.md](/quest/parked/c-retire.md): UB bug fixes only, zero new C APIs or rewrites.)*
3. **D3D11 NV12 OOB readback & GPU render bounds (`rs/moq-video/src/frame.rs:2397-2425, 2548-2590`, `render/{dmabuf,metal}.rs`, `frame/{cuda,cuda_vulkan,vaapi}.rs`):**
   - Validate `desc.Format == DXGI_FORMAT_NV12`, `!base.is_null()`, `pitch >= w`, and `tex_height >= h` in `d3d11::Texture::{copy_from_sample, download_i420}` (matching `apple::Locked::plane`).
   - Enforce `check_limit(&importer.device, size)` (`max_texture_dimension_2d`) in `render/dmabuf.rs:245` and `render/metal.rs:242` so oversized streams return `Err(Error::Unsupported)` instead of panicking inside `wgpu`.
   - Key `cuda_vulkan::Importer` slot caching on CUDA device/backend identity (not `|_| true`), replace `ctx.default_stream()` in `cuda::Frame::resize` (`cuda.rs:483`) with the non-default stream invariant, and avoid leaking VA-API DRM FDs/surfaces forever in `thread_local!` caches (`vaapi.rs:212-227`).
4. **`moq-audio` realtime AEC abort & `IMFMediaBuffer` lock leak (`rs/moq-audio/src/aec.rs:212, 297, 384-455`, `mediafoundation.rs:230-239`):**
   - Replace `.expect(...)` inside `State::process` (realtime audio callback) with log-and-bypass so a `sonora` error never poisons the mutex or double-panics in `Attachment::drop`; handle poisoned locks cleanly without panicking in `Drop`.
   - Unlock `IMFMediaBuffer` on error in `Locked::new` (`mediafoundation.rs:230-239`).
5. **`rs/moq-ffi` producer `finish()` `Hold` leak & Android `JNI_OnLoad` safety (`rs/moq-ffi/src/{audio,video,media,json,datagram,android}.rs`):**
   - Call `hold.release()` (even on error, once the producer is taken/closed) in `finish()` across all 9 consuming producer types (`MoqAudioProducer`, `MoqVideoProducer`, `MoqMediaTrackProducer`, `MoqMediaContainerProducer`, `MoqMediaTrackStreamProducer`, `MoqJsonSnapshotProducer`, `MoqJsonStreamProducer`, `MoqJsonWindowProducer`, and `MoqDatagramProducer` at `json.rs:324, 514, 737` and `datagram.rs:224`) so finished handles never keep broadcast routes alive until GC.
   - Null-check `vm` and wrap `JNI_OnLoad` (`android.rs:17-24`) in `std::panic::catch_unwind` so panics never unwind across `extern "system"`.
6. **`rs/moq-cli/src/transcode.rs:368`:** Remove error-variant control-flow branching on `moq_transcode::Error::NoSource` (use a typed outcome, per `AGENTS.md`), keeping the `_catalog` subscription guard at lines 353 and 383-386 (`#11474`) intact so `moq transcode` keeps waiting for the next identity when a relay route has no publisher yet.

Non-goals: rewriting `rs/libmoq`; extracting `ChildCell<T>` or splitting `rs/moq-video/src/frame.rs` (tracked in [ffi-child-cell-and-video-frame-split.md](/quest/0.23.x/ffi-child-cell-and-video-frame-split.md)); Android MediaCodec migration (`#15088`, tracked in [mediacodec-kodecs.md](/quest/0.23/mediacodec-kodecs.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified memory-safety, UB, and resource-leak bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`rs/moq-video`:**
   - Fix `encode/backend/videotoolbox.rs` and `decode/backend/videotoolbox.rs` `Sink` ownership using `NonNull<UnsafeCell<Sink>>`, plus add a platform-independent mock-callback unit test exercising concurrent refcon mutation (Miri-clean).
   - Add full NV12 format/stride/height/null validation in `d3d11::Texture::{copy_from_sample, download_i420}`, add `check_limit` in `render/{dmabuf,metal}.rs`, key `cuda_vulkan` slot cache by backend/ordinal identity, fix `cuda::Frame::resize` stream usage, and bound/clean up VA-API processor caching.
2. **`rs/moq-audio`:**
   - Remove `.expect(...)` from `aec.rs` `State::process` and recover/bypass on error or poison; unlock `buffer` on error in `mediafoundation.rs` `Locked::new`; add regression tests.
3. **`rs/moq-ffi` & `rs/libmoq`:**
   - Release `Hold` unconditionally once `finish()` consumes the inner producer across all 9 `moq-ffi` producers (`audio`, `video`, 3 `media`, 3 `json`, and `datagram`), and add regression tests asserting dropping broadcast/route handles after `finish()` withdraws the route while the producer handle is still held (covering media, JSON, and datagram producers).
   - Guard `JNI_OnLoad` with null check + `catch_unwind`.
   - Fix all 12 `dst.as_mut()` uninit out-param sites, `parse_slice`/`parse_strings`/slice alignment & `size == 0` checks, and `moq_origin_create_with` `ffi::enter` in `rs/libmoq`, with `MaybeUninit::uninit()` + unaligned zero-len pointer unit tests.
4. **`rs/moq-cli`:** Replace `Error::NoSource` matching in `transcode.rs:368` with a typed outcome while preserving the `_catalog` wait-for-next-identity guard at lines 353 and 383-386 (`#11474`).
5. **Verify:** Run `just rs fast moq-video`, `just rs fast moq-audio`, `just rs fast moq-ffi`, `just rs fast libmoq`, `just rs fast moq-cli`, and `just check`.

Public API: none (internal safety/leak fixes; `moq-transcode` internal outcome if needed stays compatible). Wire: none.

## Related

- [Extract moq-ffi ChildCell producer wrapper and split moq-video frame.rs](/quest/0.23.x/ffi-child-cell-and-video-frame-split.md) - structural follow-up eliminating the duplicated producer/frame glue
- [Prove moq-ffi cancellation and demand-release invariants with klaw and Kani](/quest/0.24/ffi-lifecycle-proofs.md) - covers `finish()` `Hold` release in formal lifecycle checks
- [Retire rs/libmoq once generated C bindings ship](/quest/parked/c-retire.md) - `rs/libmoq` remains frozen (UB fixes only)
