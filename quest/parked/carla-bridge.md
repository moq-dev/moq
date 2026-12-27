# [M] A vendor-free CARLA bridge

## Goal

`demo/carla/bridge` holds no vendor code. It hands moq-video one
`Surface::Vulkan` per capture with `Kind::Auto`, and moq-video picks the
import and encoder: NVENC on NVIDIA, Vulkan Video on AMD. The bridge names no
backend and no vendor ID. It encodes H.264 or H.265, and the worker publishes
whichever it is. `just carla bridge-gpu` runs the stand-in test on an AMD and
an NVIDIA host.

This is the end-to-end test that moq-video's API carries a GPU frame from an
external producer to any vendor's encoder without a CPU round trip. CARLA
itself stays on NVIDIA; the stand-in proves the bridge elsewhere.

## Plan

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit): the CARLA
demo stays in this repository for now, because moq.dev hosts it as a demo
(rejected: moving it to Kixel, where AGENTS.md then sent robotics work). The
bridge therefore stays a consumer of moq-video's external Vulkan images
(`frame::vulkan`).

moq-video owns the surface, the backend selection, the Vulkan Video backend,
and its hardware tests. This quest only removes what the bridge still pins.

Already done: the bridge passes the plugin's device and driver UUID as
`encode::Config::input`, imports each slot with the exporter's
`memoryTypeIndex` and allocation size, recycles slots on moq-video's
completion, and takes keyframes from `Encoded::keyframe`. The plugin and the
stand-in hand each slot over through `VK_QUEUE_FAMILY_EXTERNAL`, and
`carla_bridge_source_acquire` reports whether a slot was encoded or skipped,
so the producer reacquires it after the right timeline value. Its parameter-set
probe opens the camera's own backend with a CPU picture.

- Selection: switch `stream.rs` `config` from `Kind::Named("nvenc")` to
  `Kind::Auto`. A device no backend imports must be refused, never sent to
  openh264. #5771 made openh264 opt-in, but the hand-written moq-c still
  enables it, so a workspace build can unify it on; check that refusal in a
  test built with `openh264`.
- Build: the bridge's moq-video dependency turns on only `nvidia`
  (`demo/carla/bridge/Cargo.toml`); add the Vulkan Video encoder's feature.
- Probe: a CPU picture only works on a backend that also takes CPU input.
  Probe the chosen backend with a synthetic GPU surface of the camera's type
  before sending `Event::Config`. Taking parameter sets from the first live
  keyframe deadlocks: `Event::Config` creates the track, only demand for the
  track starts rendering (`sim/moq_carla_sim/bridge.py`, `stream.rs`), so no
  keyframe comes before the advert. Test that a stream is advertised with no
  subscribers (found re-reviewing
  [moq-dev/moq#9643](https://github.com/moq-dev/moq/pull/9643)).
- Pipelined output: `stream.rs` labels every packet `receive()` returns with
  the latest submission's frame number and timestamp, and drops a replaced
  encoder unflushed, while the Vulkan backend keeps about 3 submits in flight.
  Publish each packet with `Encoded::timestamp` and the source frame number
  looked up from a small per-rendition timestamp-to-frame map, and drain an
  encoder before dropping it. A backend may also hold a submitted frame
  until a later submission, so when capture pauses with a subscriber still
  connected, flush the in-flight frames at that idle boundary without
  dropping the encoder. Decided 2026-11-29 (maintainer, /quest-run): the boundary is a per-source
  pause or detach event the sim sends after that camera's final frame
  submission, not the world tick stopping, since another camera or a driver
  can keep the shared world ticking (`demo/carla/bridge/src/stream.rs:181`,
  `demo/carla/sim/moq_carla_sim/world.py:757`); test that a detached
  camera's tail publishes while the world keeps ticking.
- Codec (H.264 and H.265): the probe's SPS/PPS filter becomes codec-generic.
  - The worker names each rendition's codec in its request, and
    `Event::Config` echoes it.
  - Both sides reject trailing bytes and the worker requires an exact hello
    `VERSION`, so defaults cannot make this compatible. Recommended: bump
    `VERSION`, so a mismatched bridge and worker fail at hello naming both
    versions; test the refusal both ways. Open, if mixed versions must run:
    negotiate at hello and keep the v1 layout for H.264.
  - `sim/moq_carla_sim/bridge.py` publishes `H264` or `H265` instead of
    hardcoding `H264`.
- Scaling: one render still feeds the 426x240 and 1280x720 renditions,
  scaled on the GPU. GPU-side copies are allowed; a CPU round trip is not.
- Test: the stand-in (`tests/standin/mod.rs`) stops requiring vendor
  `0x10de` and renders on the GPU `gpu.sh` found, by PCI vendor.
  - `tests/gpu.rs` decodes with `h264::config` and a named `nvdec`, and
    `Worker::open` parses every `Event::Config` with `h264::config` too:
    choose the parser from the rendition's codec in both paths, take the
    codec from the frame (H.264 or H.265) with `Kind::Auto`, and enable a
    decoder each host has (`vaapi` on AMD, `nvidia` on NVIDIA) as a
    dev-dependency feature.
  - It submits several frames before collecting output, so pipelined
    encoders are exercised.
  - Stand-in alignment ([#14100](https://github.com/moq-dev/moq/issues/14100)
    item 2): `tests/standin/mod.rs` currently uses Vulkan 1.2 core timeline
    semaphores (`tests/standin/mod.rs:63, 100-104`), calls CPU
    `device.wait_semaphores` before every slot reuse
    (`tests/standin/mod.rs:340-354`), and submits the copy and `ready`
    timeline signal in one `vkQueueSubmit` (`tests/standin/mod.rs:506-514`),
    so the skipped-slot test (`tests/gpu.rs:433-451`) does not exercise the
    real plugin's sequence. Align the stand-in with the Unreal plugin
    (`VK_KHR_timeline_semaphore`, separate empty timeline-signal submit, and
    unwaited concurrent `SIMULTANEOUS_USE` skipped-slot reacquire), matching
    the sequence landing in [moq-dev/carla#10](https://github.com/moq-dev/carla/pull/10)
    and [moq-dev/carla#11](https://github.com/moq-dev/carla/pull/11).
  - `bridge/gpu.sh` gains an AMD branch that runs the test with the host's
    RADV ICD visible to the Nix Vulkan loader.
  - An Intel-only host still skips: the plugin exports `OPAQUE_FD`, which
    VA-API cannot take.
  - Run H.264 and H.265 on AMD, and the NVIDIA branch on a CARLA host.
- Docs: `demo/carla/README.md` and the crate description stop saying NVENC.

## Related

- [GPU CI](/quest/0.24/gpu-ci.md) - gates NVIDIA correctness on hardware in the merge queue
- [Move and remove demo/carla from moq in 0.23](/quest/0.23/remove-demo-carla.md) - `demo/carla` is frozen in `moq` and scheduled to move to `moq-dev/carla` in `0.23`
