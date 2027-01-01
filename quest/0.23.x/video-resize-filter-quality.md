# [S] Benchmark and upgrade I420::resize CPU convolution filter defaults

## Goal

Measure downscale/upscale perceptual quality (VMAF/SSIM, ringing/aliasing) and
CPU cost across `fast_image_resize` convolution filters in
`moq_video::frame::I420::resize` (isolating scaling from `kodecs-h264` RD
efficiency), update each scaling direction (downscale and upscale) to its
measured best internal default (or explicitly keep `Bilinear` for a direction
if the ablation shows sharper filters fail quality, CPU, or GPU-parity bars),
and verify GPU-vs-CPU resize parity, `test/video-quality` budgets, and
transcode CPU budgets do not regress.

Non-goals: exposing a public filter knob on `moq_video::resize::Config`;
rewriting GPU scaling shaders or kernels (`cuda.rs` / `nv12_resize.cu`,
VideoToolbox, D3D11, VA-API, Jetson VIC); or tuning `kodecs-h264`
rate-distortion efficiency (file a cross-repo issue in `moq-dev/kodecs` if
ablation attributes a material share of the VMAF gap to encoder RD).

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15157](https://github.com/moq-dev/moq/issues/15157).

Decided 2027-01-01 (orchestrator, `/quest-import` of `#15157`): ✅ plan `[S]` in
`0.23.x` to ablate CPU scaling against `kodecs-h264` RD efficiency, benchmark
`fast_image_resize` convolution filters separately for downscale and upscale,
and adopt the measured best internal default per direction (including keeping
`Bilinear` where it wins on quality/CPU/parity) while keeping
`moq_video::resize::Config` unchanged (rejected: blind immediate filter swap;
exposing a public resize filter config knob; closing without measuring).

### Verified locations on `origin/main`

- `rs/moq-video/src/frame.rs:637, 1227-1276`: `I420::resize` hardcodes
  `ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))`
  for CPU Y/U/V scaling, used on ingest downscale at
  `rs/moq-video/src/encode/encoder.rs:869-875` and `moq play --output-video`
  upscale at `rs/moq-cli/src/play/file.rs:574-580`.
- `rs/moq-video/src/thumbnail.rs:431`: calls
  `Resizer::new().resize(&src, &mut dst, None)?`, which uses
  `fast_image_resize`'s default (`ResizeAlg::Convolution(FilterType::Lanczos3)`).
- `rs/moq-cli/Cargo.toml:41`: default features enable `kodecs-h264-encode`
  rather than `openh264`, so `#15157`'s 8.3-point VMAF delta (`26.13` vs
  `34.43` at 180p / 398 kbps between `moq-native-relay` and `moq-js-relay`)
  conflates CPU scaler blur with `kodecs-h264` vs OpenH264 RD efficiency.
- `rs/moq-video/src/resize.rs:1-26`: `moq_video::resize::Config` contains only
  `output` and `device`; keep it unchanged (no public filter option).
- `rs/moq-transcode/benches/ladder.rs:86-99`: transcode ladder fanout benchmark
  exercising `frame.resize` (`Scale::Caller` / `Scale::Encoder`).
- `test/video-quality/budgets.json` (run via `just test video-quality`):
  scores every software transcode, resubscribe, fetch, and splice row through
  `I420::resize`, enforcing `vmaf_pop`, `flicker_pop`, and `vmaf_dip` budgets
  weekly.
- Platform GPU-vs-CPU parity tests asserting `mae < 4` (or close tolerances)
  against `I420::resize`:
  - `rs/moq-video/src/frame/tests.rs:376-410` (`i420_resize_follows_gradients`,
    `pixel_buffer_resize_matches_cpu`) and `:532-580`
    (`d3d11_resize_matches_cpu`, `d3d11_resize_along_one_axis_keeps_every_row`
    with sharp triangle-wave `banded_i420`).
  - `rs/moq-video/src/frame/cuda_test.rs:172-184, 746-754`
    (`vulkan_cuda_convert_resize_encode`, `cuda_resize_matches_cpu`).
  - `rs/moq-video/src/encode/backend/vaapi.rs:922-925`
    (`a_refused_dmabuf_is_resized_on_the_cpu`) and
    `rs/moq-video/src/encode/backend/vaapi/vaapi_gpu.rs:219-225`.
  - `rs/moq-video/src/encode/backend/v4l2/jetson/test.rs:544-560`.

### Implementation steps

1. **Mandatory ablation (isolate scaling from encoder RD)**:
   - Measure `FilterType::Bilinear`, `FilterType::Hamming` (**downscale
     only**, support `1.0`, zero negative lobes / no ringing, Bilinear-class
     CPU cost, unsuitable for upscaling), `FilterType::Mitchell`,
     `FilterType::CatmullRom`, and `FilterType::Lanczos3` separately for:
     - Downscale only (720p -> 360p, 720p -> 180p).
     - Upscale only (360p -> 720p, 180p -> 720p; excluding `Hamming`).
     - Full round-trip (downscale -> fixed bitstream or identical encoder ->
       upscale, using `just test video-quality` for the software transcode
       round-trip), plus an apples-to-apples `kodecs-h264` vs `openh264` check
       under the same scaler so the VMAF share from scaling vs encoder RD is
       reported explicitly in `## Validation`.
   - Evaluate VMAF/SSIM alongside ringing/overshoot and aliasing across natural
     video and synthetic sharp-edge/text patterns, and measure CPU cost on both
     standalone `I420::resize` and `rs/moq-transcode/benches/ladder.rs`
     (including whether chroma U/V can use a cheaper filter such as `Bilinear`,
     `Hamming`, or `Mitchell` if higher-tap chroma adds CPU cost without
     measurable quality gain).
   - If encoder RD accounts for a material part of `#15157`'s gap, file a
     follow-up issue in `moq-dev/kodecs` with the ablation table instead of
     expanding this quest.
2. **Apply measured per-direction internal defaults in `rs/moq-video/src/frame.rs`**:
   - For each direction (downscale and upscale), switch `I420::resize`
     (`rs/moq-video/src/frame.rs:1227-1276`) to the measured winner, or keep
     `Bilinear` for a direction if the ablation shows sharper filters fail the
     quality, CPU, or GPU-parity (`mae < 4`) bars, delivering the ablation
     table and rationale in `## Validation`. Handle mixed-axis resizes cleanly
     and preserve the thread-local `Resizer` cache.
   - Account for negative-lobe ringing/overshoot when choosing between
     `Hamming`/`Mitchell` vs `CatmullRom`/`Lanczos3` so sharp edges, text, and
     GPU-vs-CPU parity checks do not regress.
   - Keep `moq_video::resize::Config` unchanged (`rs/moq-video/src/resize.rs`).
   - Update stale bilinear-only doc comments (`rs/moq-video/src/frame.rs:1224`,
     `rs/moq-video/src/frame/cuda_test.rs:717`) if the filter policy changes.
3. **Verify parity, video-quality budgets, and CPU budgets**:
   - Add deterministic unit tests in `rs/moq-video/src/frame/tests.rs` covering
     downscale and upscale behavior: gradient accuracy, bounded ringing /
     overshoot on sharp steps (including a platform-independent `banded_i420`
     vs bilinear-reference `mae < 4` check so Windows D3D11 parity is guarded
     on Linux), and for every direction that switches off `Bilinear`, an
     edge-preservation regression test that fails under `Bilinear`.
   - Run `just test video-quality` and, if the downscale filter changed,
     re-measure and update any moved `vmaf_pop`, `flicker_pop`, or `vmaf_dip`
     entries in `test/video-quality/budgets.json` in the same PR so Weekly
     `--enforce` stays green.
   - Verify hardware GPU-vs-CPU parity where available: run `just rs nvidia`
     (`cuda_test.rs`) on an NVIDIA host and `just rs gpu` (`vaapi_gpu.rs`) on a
     VA-API host; record `VideoToolbox` (Apple), `D3D11` (Windows), or `Jetson`
     as unverified in `## Validation` if not run on those hosts.
   - Run `cargo bench -p moq-transcode --bench ladder`, `just rs fast moq-video`,
     and `just ci`, recording before/after quality and CPU tables in
     `## Validation`.

Public API: none. Wire: none.

## Hosts

- linux - run `just test video-quality`, `just rs nvidia` (on an NVIDIA GPU host for `cuda_test.rs`), and `just rs gpu` (on a VA-API GPU host for `vaapi_gpu.rs`)

## Closes

- [#15157](https://github.com/moq-dev/moq/issues/15157)
