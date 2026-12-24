# [L] Video hardware validation

## Goal

The encode, capture, and zero-copy paths that were written but never run on
real hardware get run on it, and what breaks gets fixed.

## Plan

Every item here is blocked on a physical machine rather than on code, which is
why they stay parked together. Decided in the 2026-09-30 audit:
the KDE DMA-BUF capture and PipeWire camera validations fold in here, and the
V4L2 `VIDIOC_EXPBUF` source is dropped with the export itself (see
[#2819](/quest/0.24/2819-moq-video-carry-pipewire-dma-bufs-safely-into-the-vulkan.md)).

Decided 2026-10-08: the VAAPI low-power entrypoint check is dropped. Neither
Meteor Lake nor the Arrow Lake test host exposes `EncSliceLP`, so no machine
on hand reaches that fallback. A render node other than the first is checked
by [VA-API external images](/quest/parked/vaapi-vulkan-import.md).

Decided 2026-11-15 (maintainer, /quest-complete): ✅ split the items the
`windows` host (RTX 2070, no camera) can run today, the Windows GPU probes and
the two dx12 export tests, into [Windows GPU tests](/quest/0.22.x/windows-gpu-tests.md)
(rejected: splitting them into the lab; keeping everything here until the
whole hardware set is on hand).

- **Windows Media Foundation capture**: the camera opens while capture is
  enabled and closes when it is disabled, so the LED is off whenever capture
  is; with the `on_demand` opt-in it also opens and closes as the first viewer
  arrives and the last leaves. NV12 delivery from MJPEG and YUY2 cameras,
  and the ignored `mediafoundation_camera_texture` encode test, which needs
  a camera and a GPU.
- **Media Foundation on multiple GPUs**: on Windows with two Direct3D12
  GPUs that both encode H.264, run
  `just rs test -p moq-video --features render,openh264 --run-ignored only media_foundation_encodes_on_each_adapter`.
  Each adapter must encode its own export on the GPU through the probe
  and a newly opened encoder. In
  [moq-dev/moq#11893](https://github.com/moq-dev/moq/pull/11893), Intel
  Graphics 32.0.101.9033 passed. The RTX 5060 Ti (621.14) enumerated
  NVIDIA's H.264 MFT alone, but `ActivateObject` returned `0x8000FFFF`
  with and without adapter filtering. Recheck on a machine where both
  MFTs activate.
- **Media Foundation texture encode on Intel and AMD**:
  [moq-dev/moq#10565](https://github.com/moq-dev/moq/pull/10565) moved
  `MFT_MESSAGE_SET_D3D_MANAGER` to the first frame, after the output type is
  set at open (`rs/moq-video/src/encode/backend/mediafoundation.rs`). Only
  NVIDIA's MFT was verified, and a refusal there ends the encoder with no
  fallback. Run a hardware texture encode (H.264 and H.265) on an Intel and
  an AMD GPU and confirm both MFTs accept that order. Decided 2026-12-05
  (maintainer, feature review
  [moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)): ✅ ship
  the order in 0.22.0 and verify it here (rejected: clearing the output type
  before `SET_D3D_MANAGER` before the cut, an untested change of its own).
- **Windows.Graphics.Capture beyond one monitor**: run `just rs wgc` on a
  machine with two monitors and on a hybrid-GPU laptop (a monitor on each
  adapter), checking that `display:N` follows `moq devices` and that the
  monitor on the integrated GPU captures. Unplug a captured monitor: WGC
  raised no `Closed` for a destroyed window on Windows 11 25H2, and displays
  have no poll to fall back on, so confirm the stream fails rather than
  repeating its last frame. On a Windows 10 2004+ machine, confirm the
  yellow capture border appears (no borderless access there).
- **A separate cursor on a scaled display**: run `just rs wgc` on a Windows
  monitor above 100% scaling, and `just rs macos-cursor` on an unlocked Retina
  Mac whose terminal may record the screen. Both compare the pointer that
  `capture::Cursor::Separate` reports with a drawn one, so far only at 1x.
- **A GPU export on a Mac**: the [studio](https://github.com/moq-dev/studio),
  the export's main consumer, confirms in its own repository that its Output
  panel reports no readback on an Apple Silicon Mac.
- **A live camera run per platform**: capture needs device permission that a
  headless or agent process cannot grant itself.

### PipeWire DMA-BUF capture on KDE

Reported in [#2893](https://github.com/moq-dev/moq/issues/2893). On a
KDE/Wayland desktop the portal source was selected, but the ignored
`portal_captures_frames` test never received a frame and timed out at 120
seconds:

```sh
cargo nextest run --profile ci -p moq-video --all-features --run-ignored ignored-only portal_captures_frames --no-capture
```

- Reproduce the post-selection timeout, then add tracing around portal
  completion, PipeWire connection, format fixation, buffer allocation, and
  first-frame delivery to locate the stall.
- A DMA-BUF-capable compositor produces `Surface::DmaBuf`; confirm the linear
  DMA-BUF CPU fallback and shared-memory capture still work when DMA-BUF is
  unavailable.
- Refine the ignored test so this failure is distinguishable from a
  portal-selection timeout.

### PipeWire cameras on a portal and a Pi

Open `pipewire` and one `pipewire:<node>` in a sandbox, where the portal
raises its permission dialog, and on a Raspberry Pi whose CSI camera is a
PipeWire node (spa-libcamera). Record the mode that opened, whether frames
arrived, and whether the producer used one memory block or one per plane.
No new capture API, and no libcamera source.

A separate-plane producer is not planned; if that is why a
Pi produces nothing, write it down and stop. `doc/lib/rs/moq-video.md` says
both paths are reachable; correct that sentence if one cannot capture.

### Fixes

Fix only a defect a run hits. Precedent for what this catches: NVENC
validation on an RTX 3070 Ti found that NVENC rejects stream-ordered pool
memory, so buffers registered with it must come from plain `cuMemAlloc`. That
is not a bug any amount of review finds.

## Required

- [Video validation hardware is on hand](/quest/parked/video-hardware-access.md) - the machines to run it on

## Related

- [Windows GPU tests](/quest/0.22.x/windows-gpu-tests.md) - the Windows GPU probes and dx12 export tests split out to run on the `windows` host
- [#2819](/quest/0.24/2819-moq-video-carry-pipewire-dma-bufs-safely-into-the-vulkan.md) - the DMA-BUF import validation this capture feeds
- [Embedded video path](/quest/parked/video-embedded.md) - presenting on a Pi, which is a different gap
