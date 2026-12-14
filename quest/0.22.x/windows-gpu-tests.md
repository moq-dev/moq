# [M] The Windows GPU tests run on a real GPU

## Goal

The ignored moq-video tests that need a Windows GPU, and that no CI runner
hosts, pass on the maintainer's `windows` host (Windows 11, Intel Graphics and RTX 5060 Ti),
and what a run breaks is fixed.

## Plan

The serial Windows run on 2026-12-14 used Intel(R) Graphics 32.0.101.9033
for every hardware test by default. Temporary adapter and MFT logging
confirmed the selection. The DX12 software refusal test used Microsoft
Basic Render Driver 10.0.26100.10248. The host also has an NVIDIA GeForce
RTX 5060 Ti, driver 621.14 (32.0.16.2114).

Run from the checkout root with `just rs test -p moq-video --features
capture,openh264,render --lib --run-ignored all --no-capture --no-fail-fast
-E 'test(/d3d11_resize_|mediafoundation_resized_texture_reencodes_in_place|wgc_conversion_|wgc_nv12_encodes_with_matching_color_on_gpu_and_software|mediafoundation_cpu_rgba|mediafoundation::tests::quality_under_a_cap|render::export::dx12::tests::/)'`.
Nextest's `--no-capture` runs one test at a time. Keep doing so because
`VideoProcessorBlt` can hang on affected drivers.

Passed on Intel: all four `d3d11_resize_*` cases, `mediafoundation_resized_texture_reencodes_in_place`,
`mediafoundation_cpu_rgba`, `wgc_conversion_workload`, and both hardware DX12
exports. The WARP refusal passed too. With the D3D11 adapter set to
NVIDIA, all four resize and three WGC conversion probes passed. Filtering
the default MFT enumeration for NVIDIA found no usable NVIDIA encoder.

The two WGC color conversions and WGC encode also passed on Intel after
submitting the synthetic BGRA upload. Without submission, a red frame
read back as black (Y=16 instead of 81 at every pixel). Intel Quick Sync
omitted the 640x480 H.264 SPS color description, but the decoder inferred
BT.601 and recovered red. Both encoders passed at both resolutions.

Remaining work:

- Rerun `encode::backend::mediafoundation::tests::quality_under_a_cap`
  after the [rate control fix](/quest/0.22.0/mf-h264-bitrate-cap.md).
  Intel Quick Sync H.264 reported CBR, no QP floor and a three-frame
  buffer. Calm at 8 Mbps averaged 7999496 bps and peaked at 7999504.
  Busy at 2 Mbps averaged and peaked at 6000000 bps despite reading back
  2000000 bps and a 25000-byte buffer. The assertion stopped the test
  before H.265. With the driver's own buffer, busy peaked at 2382240 bps
  both before and after the change to 1 Mbps.
- Repeat the 4000 kbps cap measurements below after fixing rate control.
  Use `cargo run --release -p moq-video --example encode-presets -- <clip>.yuv 1280x720 30 4000000 mediafoundation <h264|h265> low-latency`
  for 300 I420 frames per scene. Static is the first testsrc2 frame
  looped, talking head is [Akiyo](https://media.xiph.org/video/derf/y4m/akiyo_cif.y4m)
  scaled to 960x720 and centered on black, and high motion is mandelbrot.

Intel Graphics 32.0.101.9033, mean / peak kbps (rolling one-second
peak), no skipped frames:

| Scene | Intel Quick Sync H.264 | Intel Hardware H.265 |
| --- | --- | --- |
| Static | 3980 / 4151 | 199 / 428 |
| Talking head | 3980 / 4104 | 2721 / 3076 |
| High motion | 3989 / 4190 | 3988 / 4158 |

Decided 2026-12-14 (afk, /quest-afk): require an explicit SPS description
from OpenH264 alone. Media Foundation's color attributes are requests.
Keep decoded color and pixel checks for both encoders.

The camera test stays in [Video hardware validation](/quest/parked/video-hardware.md),
which also remains the owner in `sh/gh/test-inventory.allow`.

Public API: none. Wire: none.

## Hosts

- windows - a Windows GPU with Direct3D11 video processing and a Media Foundation hardware H.264 encoder

## Closes

- [#10569](https://github.com/moq-dev/moq/issues/10569)

## Related

- [Video hardware validation](/quest/parked/video-hardware.md) - the hardware paths that still wait on cameras and other machines
