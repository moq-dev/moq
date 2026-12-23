# [S] Adopt kodecs-vaapi's redesigned frame and encode/probe APIs

## Goal

`moq-video`'s VA-API encode, decode, and DMA-BUF frame paths use `kodecs-vaapi`'s redesigned APIs, deleting the output bitstream keyframe scan, the copied `va_profile` mapping and `offered()` probe workaround, and untyped DMA-BUF fallback handling (so a failed encode no longer looks like an unsupported DMA-BUF format), with no change to `moq-video`'s public API.

Non-goals: new VA-API features, Vulkan import changes, or public API changes.

## Plan

Per [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) (`quest/m2/kodecs-vaapi-frames.md` and `quest/m2/kodecs-vaapi-api.md` upstream), `kodecs-vaapi` makes `ExportedFrame::descriptor` private, returns remaining frames inside `DecodeError::frames`, returns `{ bytes, keyframe }` and a typed DMA-BUF refusal vs encode failure enum from `Encoder::encode_dmabuf` / `Processor::resize`, takes `NonZeroU32` bitrate, and lets `decode::probe` check a profile directly.

- Bump `kodecs-vaapi` in `Cargo.toml`, `Cargo.lock`, and `rs/Cargo.nix`.
- In `rs/moq-video/src/encode/backend/vaapi.rs`:
  - Delete the `keyframe_unit` bitstream scan (`:218-219`) and read the `keyframe` flag returned by `kodecs-vaapi`.
  - Match the typed error enum from `encode_dmabuf` (`:160-172`) so only a refused DMA-BUF format/modifier falls back to CPU copies, while a real encode failure surfaces as an error.
  - Pass `NonZeroU32` bitrate to `Encoder::new`.
- In `rs/moq-video/src/decode/backend/vaapi.rs`:
  - Delete `va_profile` (`:305`) and `offered()` (`:139,315`) and ask `kodecs_vaapi::decode::probe` with the profile directly (`:107-140`).
  - Handle `DecodeError::frames` from `take_frames` and `flush` so valid decoded pictures are not dropped when one surface fails to download.
- In `rs/moq-video/src/frame/vaapi.rs` (and `rs/moq-video/src/render/dmabuf.rs` if touched):
  - Update `ExportedFrame` access (`frame.descriptor` at `rs/moq-video/src/frame/vaapi.rs:291-313`) to use the borrowed layout/fd accessors or `try_clone_fd`, and handle `Processor::resize`'s typed error enum.
- Verify no `kodecs_vaapi` types leak into `moq-video`'s public API, and run `moq-video` and `moq-transcode` VA-API GPU tests on a Linux VA-API host (`desktop`).

Public API: none. Wire: none.

## Hosts

- linux - needs an Intel or AMD GPU with VA-API to run VA-API hardware tests

## Waiting

- moq-dev/kodecs: a `kodecs-vaapi` release ships both the frame-safety and encode/probe API redesigns. Check: `quest/m2/kodecs-vaapi-frames.md` and `quest/m2/kodecs-vaapi-api.md` are gone from `moq-dev/kodecs`'s `main`, and crates.io lists that release.

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream API redesign plan
