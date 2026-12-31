# [S] Extract moq-ffi ChildCell producer wrapper and split moq-video frame.rs

## Goal

Eliminate two sources of duplicated platform/lifecycle glue in `rs/moq-ffi` and `rs/moq-video` without changing public APIs (`just api-diff --deny`):

1. **`rs/moq-ffi` unified `ChildCell<T>` / `OwnedProducer<T>` wrapper (`rs/moq-ffi/src/{audio,video,media,json,datagram,producer}.rs`):** Replace the 9 duplicated `Mutex<Option<Inner>>` + `Hold` + `Child::close` + `finish` implementations across `MoqAudioProducer`, `MoqVideoProducer`, `MoqMediaTrackProducer`, `MoqMediaContainerProducer`, `MoqMediaTrackStreamProducer`, `MoqJsonSnapshotProducer`, `MoqJsonStreamProducer`, `MoqJsonWindowProducer`, and `MoqDatagramProducer` with one small wrapper whose `take()`, `close()`, and `finish()` unconditionally release `Hold` (even on error), making the `finish()` broadcast-lifetime leak structurally unrepresentable.
2. **Split `rs/moq-video/src/frame.rs` (3,290 LOC) into platform submodules:** Extract `frame/{i420,dmabuf,apple,android,d3d11}.rs` alongside existing `frame/{cuda,vulkan,vaapi}.rs`, and share one validated plane-copy/stride/bounds helper across platforms so platform backends cannot drift on stride/null/format checks (like D3D11 vs CoreVideo).

Non-goals: modifying frozen `rs/libmoq` (tracked in [c-retire.md](/quest/parked/c-retire.md)); changing UniFFI signatures or generated `py/`/`cpp/`/`c/` bindings.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ extract `ChildCell<T>` in `rs/moq-ffi` and split `rs/moq-video/src/frame.rs` into platform submodules in `0.23.x` so producer `Hold` release and plane-copy bounds are enforced structurally (rejected: leaving 5 duplicated producer lifecycle copies and a 3.3k-LOC mixed-platform `frame.rs`).

### Steps

1. **`rs/moq-ffi`:**
   - Introduce an internal `ChildCell<T>` (or `OwnedProducer<T>`) owning `Mutex<Phase<T>>` + `Hold`, with `lease()`, `close()`, and `finish()` methods that guarantee `hold.release()` runs whenever the inner producer is consumed or closed (including error/cancel paths).
   - Migrate all 9 consuming producer types in `audio.rs`, `video.rs`, `media.rs`, `json.rs`, and `datagram.rs` onto it and delete the duplicated boilerplate.
2. **`rs/moq-video/src/frame/`:**
   - Split `rs/moq-video/src/frame.rs` into `frame/mod.rs` plus `frame/{i420,dmabuf,apple,android,d3d11}.rs` (matching `cuda.rs`, `vulkan.rs`, `vaapi.rs`).
   - Extract a shared validated plane-copy helper checking `!base.is_null()`, `stride >= row_bytes`, and `height >= rows` used by both CoreVideo and D3D11 readbacks.
3. **Verify:** Run `just rs fast moq-ffi`, `just rs fast moq-video`, `just api-diff --deny`, and `just check`.

Public API: none. Wire: none.

## Related

- [Fix memory safety, UB, and resource leaks in moq-video, moq-audio, moq-ffi, libmoq, and moq-cli](/quest/0.22.0/native-media-and-ffi-ub-fixes.md) - immediate `0.22.0` fixes for `finish()` `Hold` leaks and D3D11 NV12 OOB readback
- [Prove moq-ffi cancellation and demand-release invariants with klaw and Kani](/quest/0.24/ffi-lifecycle-proofs.md) - simpler once all producers share one lifecycle wrapper
