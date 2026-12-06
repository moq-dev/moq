# [XL] Vulkan Video encode on AMD

## Goal

moq-video encodes an external `Surface::Vulkan`
with Vulkan Video on AMD (RADV), in H.264 and H.265, scaled per rendition on
the GPU, with no CPU round trip. An ignored hardware test proves it on an
RX 9070, and `Kind::Auto` picks this backend for a surface on an AMD device
with no caller change: the caller sets `encode::Config::input`, and the
backend registers as a hardware candidate with `vulkan: true` in
`rs/moq-video/src/encode/backend/mod.rs`.

Non-goal: running CARLA itself on AMD.

## Plan

Decided 2026-12-06 (maintainer): Native producers attest the exported opaque
allocation size, memory type, and image creation parameters. They release the
image to the external queue family before signalling ready and reacquire it
after the consumer's completion signal. The in-tree wgpu exporter performs
these transfers internally, preserving Studio's `Exporter::new` call.
Existing native producers migrate to the unsafe slot contract. The maintainer
rejected limiting the backend to renderer-owned surfaces.
[Decision](https://github.com/moq-dev/moq/pull/10836#issuecomment-7464977043)

Moved from m5 to m3 on 2026-11-25 (maintainer, /quest-plan from the studio):
the studio is its consumer. On the maintainer's Radeon (RDNA2 iGPU, Fedora),
VA-API reads the studio's canvas back through the CPU at 14 ms a 1080p frame,
over the 12.5 ms its 60 fps check allows, so a new show starts at 30 fps
(rejected: speeding up that readback route, which stays a CPU round trip).
That host's RADV, from Nix Mesa 26.3, exposes `VK_KHR_video_encode_h264` and
`_h265`, so it can run the hardware test beside the RX 9070. The studio's
[pin quest](https://github.com/moq-dev/studio/blob/main/quest/m0/pin-amd-encode.md)
waits on this one.

Decided 2026-10-05 in a `/quest-plan` interview (paper trail in the PR that
added this quest):

- Vulkan Video, not VA-API on radeonsi. RADV on RDNA4 exposes
  `VK_KHR_video_encode_h264`, `_h265`, and `_av1` by default (Mesa 25.2+,
  verified on an RX 9070 with Mesa 26.0.8). An `OPAQUE_FD` image exported by
  another `VkDevice` on the same driver and device UUID imports into ours.
  VA-API on radeonsi would need a DMA-BUF export plus explicit sync, and one
  report says AMD's VA encoder refuses external input.
- Hand-rolled on ash, about 1.5-2k lines of Vulkan Video. Rejected:
  - patching gpu-video upstream. It creates its own `VkDevice`, enables no
    external semaphore, and has no import API.
  - forking gpu-video into moq-dev.
  - pixelforge, which needs git ash and is not on crates.io.

  Why: moq-video owns device creation, so it enables
  `VK_KHR_external_memory_fd` and `VK_KHR_external_semaphore_fd` itself. That
  lets it import the producer's `OPAQUE_FD` BGRA image as a dedicated
  allocation with create info identical to the exporter's. It also leaves
  AV1 possible later.
- Re-checked against gpu-video 0.5.0 on 2026-11-13: still ✅ ash (rejected:
  gpu-video 0.5). 0.5 is on wgpu 30 and ash 0.38, and its wgpu-based
  `request_device_with_video_support` gets `VK_KHR_external_memory_fd` from
  wgpu-hal, so memory import alone would now work. Still missing:
  `VK_KHR_external_semaphore_fd` (neither gpu-video nor wgpu enables it, and
  `VideoDeviceDescriptor` takes no extra extensions), so the producer's
  timeline can't be waited on the GPU, and any live bitrate change, since rate
  control is fixed at creation while moq-video follows the send estimate.
- Borrow 0.5's throughput design, which reached about 98% encoder use: let a
  few submits stay in flight (it defaults to 3), rotate several input
  pictures so conversion overlaps the previous encode, and order consecutive
  encodes explicitly. Its completion thread wakes on a semaphore the CPU
  signals when it queues work, rather than sleeping and polling.
- H.264 and H.265. AV1 is out of scope.
- The bar is no CPU round trip; GPU-side copies are allowed.

Building it:

- Device: pick the physical device whose device and driver UUID match the
  surface. Enable the video encode queue, H.264 and H.265 encode, external
  memory, and external semaphore extensions. Import the timeline and wait on
  the producer's ready value on the GPU. Signal its done value once the
  encode has read the image, so slots recycle. Pair the timeline with
  release and acquire barriers for the external image in both directions,
  with matching layouts. Test rendering and encoding on separate devices
  with a reused slot so synchronization and ownership are both exercised.
- Input: one compute pass reads the imported image and writes each
  rendition's NV12 encode input picture, converting and scaling in one step.
  Cover the renderer's RGBA export as well as a BGRA surface from an external
  producer.
- Low latency is reachable with:
  - CBR with `virtualBufferSizeInMs`;
  - tuning mode `LOW_LATENCY` or `ULTRA_LOW_LATENCY`;
  - `consecutiveBFrameCount` 0;
  - IDRs placed by the app, for `Encoder::cut` and `Gop`.
- ash: crates.io's newest is 0.38 (Vulkan 1.3.281), checked 2026-10-05.
  - It carries the final `VK_KHR_video_encode_queue`, `_h264`, `_h265`, and
    `VK_KHR_video_maintenance1`, with the tuning, buffer, and B-frame fields
    above.
  - It lacks `_quantization_map` and `_av1`, which need a newer ash and are
    out of scope.
  - ash is already an optional dependency of moq-video (#4975, used by the
    `nvidia` feature). This backend's feature enables `dep:ash` the same way.
    wgpu-hal 30, under `render`, depends on the same 0.38.
- Order: the render exporter tries `HARDWARE` candidates in table order with a
  per-attempt route (`rs/moq-video/src/render/export.rs`), and VA-API's
  readback probe succeeds on the Radeon, so this backend registers ahead of
  VA-API or the studio keeps the CPU round trip (found re-reviewing
  [moq-dev/moq#9643](https://github.com/moq-dev/moq/pull/9643)).
- Packaging: Fedora's stock Mesa omits the H.264 and H.265 encoders. A device
  without the extensions is refused with an error naming them, and the
  hardware recipe reports them as missing instead of failing obscurely.

Test: an ignored hardware test in `just rs gpu`'s AMD branch renders on one
`VkDevice` and exports `OPAQUE_FD` memory and a timeline. It encodes H.264
and H.265 at two sizes, checks that the output decodes, and checks that the
slots recycle. A second ignored test runs `render::Exporter::new` with
`Kind::Auto` on the Radeon with both this backend and VA-API enabled and
checks it picks this encoder over `Route::Gpu`. Gate the backend behind its own feature. Turn it on by default
only if it costs nothing beyond cargo, per the rule in
`rs/moq-video/Cargo.toml`.

Public API: a new encoder backend and feature, and an unsafe Vulkan slot
contract for native producers. Wire: none.

## Hosts

- linux - the zero-copy hardware proof needs RADV on an AMD GPU with Vulkan Video encode support

## Related

- [VA-API encodes an external Vulkan image](/quest/m5/vaapi-vulkan-import.md) - the Intel half of the same proof
- [Intra-refresh GOPs](/quest/m4/intra-refresh/README.md) - import and playback of intra-refresh video, which this encoder does not produce
