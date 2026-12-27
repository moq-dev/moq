# [S] Benchmark kodecs-h264 vs openh264 decode and multi-threaded encode in moq-video

## Goal

Add a reproducible `swole` throughput benchmark target (`rs/moq-video/benches/h264.rs`) comparing pure-Rust `kodecs-h264` against vendored C++ `openh264` for both H.264 decoding across representative resolutions and profiles and multi-threaded H.264 encoding (`kodecs-h264-encode`), and record the measured baseline on [#14342](https://github.com/moq-dev/moq/issues/14342) to ground the `0.23` removal of `openh264` decode and future `kodecs-h264` encode work.

Non-goals: removing `openh264` decoding (tracked in [Remove C++ openh264 software decode from moq-video](/quest/0.23/video-remove-openh264-decode.md)), tuning `kodecs-h264` internals upstream, or renaming/removing the existing `rs/moq-video/benches/openh264.rs` API-overhead benchmark.

## Plan

Decided 2026-12-26 (maintainer, `/quest-import` on [#14342](https://github.com/moq-dev/moq/issues/14342)):

- ✅ Split [#14342](https://github.com/moq-dev/moq/issues/14342) into an additive `0.22.x` benchmark quest + a `0.23` breaking decode-removal quest (rejected: removing `openh264` decode in `0.22.x`, or removing it without head-to-head throughput numbers).

### 1. Benchmark harness and manifest wiring (`rs/moq-video`)

- Use `swole` (`#[swole::bench(..., items = ...)]`, `harness = false`), matching `rs/moq-video/benches/openh264.rs` and `rs/moq-video/benches/convert.rs` (the repository's benchmark harness; `bench/targets.py` and `sh/gh/benches.py` discover every `[[bench]]` target and its `required-features` automatically, placing `moq-video` in `rust-extra`).
- Add a new `[[bench]]` entry in `rs/moq-video/Cargo.toml`:
  ```toml
  [[bench]]
  name = "h264"
  harness = false
  required-features = ["openh264", "kodecs-h264-encode"]
  ```
- Leave `rs/moq-video/benches/openh264.rs` untouched in `0.22.x` so existing weekly trend names stay continuous until `0.23` removes `openh264` decode.

### 2. Decode and multi-threaded encode cases (`rs/moq-video/benches/h264.rs`)

Select backends explicitly by name (`Backend::Named("kodecs-h264")` vs `Backend::Named("openh264")`) through the inline `decode::Decoder` and `encode::Encoder` front ends so codec cost is measured directly without `Sink` thread-scheduling overhead and neither backend can silently fall back to hardware or the other software codec:

- **Decode cases** (`decode/<backend>/<clip>`):
  - Baseline/IPPP clips: synthetic 30-frame (1 s @ 30 fps) moving textured clips at `640x360`, `1280x720`, and `1920x1080` encoded in setup (outside timing) with `openh264` so both decoders decode the exact same Annex-B Constrained Baseline stream.
  - Realistic High-profile CABAC + B-frame clip: a committed 30-frame closed-GOP IDR-start 720p or 1080p textured stream (for example `1280x720` or `1920x1080` at ~2 Mbps, kept under `sh/large-files.sh`'s 500 KiB cap, generated with `ffmpeg`/`libx264 -profile:v high -bf 2 -g 30` with the exact generation command documented in the bench file, matching `rs/moq-video/src/decode/conformance.rs`). This measures the High-profile CABAC + B-frame streams that x264 and hardware encoders send in production, instead of relying on tiny 64x64 solid-color conformance fixtures for throughput evidence. (Open-GOP non-IDR starts remain excluded from paired cases because `openh264` drops them.)
  - Setup checks that both decoders emit the full frame count and bit-identical I420 planes (8-bit H.264 decode is normatively bit-exact), and each timed call asserts `received == frames` with `items = |case| case.frames` so `swole` reports wall time, ms/frame, fps, user/system CPU, and allocations.
- **Encode cases** (`encode/<backend>/<width>x<height>@<fps>`):
  - Moving textured synthetic I420 clips (30 frames per call, constructed in setup; not flat gray, so motion estimation and entropy coding do real work) swept across `640x360@30`, `1280x720@30`, `1920x1080@30`, and `1920x1080@60`:
    - Exercises `rs/moq-video/src/encode/backend/kodecs_h264.rs`'s `PIXEL_RATE_PER_THREAD = 32_000_000` thread scaling (1 thread at 360p/720p30, 2 threads at 1080p30, 4 threads at 1080p60 on ≥4-core hosts).
  - Set `encode::FrameDrops::Never` on the shared `encode::Config` so `openh264` cannot skip frames to inflate apparent throughput, and verify in setup that every encoded clip produces all 30 access units and decodes cleanly through `kodecs-h264`.
  - Keep frame counts modest (`FRAMES = 30`) so weekly `rust-extra` runtime stays bounded while codec work dominates setup/teardown.

### 3. Measurement, docs, and verification

- **Ensure OpenH264 SIMD assembly is enabled** (apples-to-apples per `quest context perf`):
  - On `x86_64`, `openh264-sys2`'s `build.rs` silently falls back to plain C when `nasm` is missing from `PATH`, and `flake.nix` does not currently include `nasm`. Put `nasm` on `PATH` for the `x86_64` benchmark build (via `nix shell nixpkgs#nasm` or adding `pkgs.nasm` on `x86_64` Linux in `flake.nix` if kept in the dev shell), clean the **release** build of `openh264-sys2` (`cargo clean --release -p openh264-sys2`, since `cargo bench` / `just bench` link `target/release` and `cc` does not rerun on `PATH` changes), build the bench target with `nasm` on `PATH` (`cargo bench -p moq-video --features openh264,kodecs-h264-encode --bench h264 --no-run`), and verify with `nm` on the release static libraries under `target/release/build/openh264-sys2-*/out/` (or the built bench binary) that SIMD assembly symbols were compiled in (`_avx2` / `_sse2` on `x86_64`, or `_neon` on `aarch64`).
- Smoke-test with `cargo bench -p moq-video --features openh264,kodecs-h264-encode --bench h264`, then run a full `swole` measurement under the benchmark lock (`just bench -- -p moq-video --features openh264,kodecs-h264-encode --bench h264`, ≥ 5 trials per `quest context perf`).
- Verify `python3 bench/targets.py` and `python3 sh/gh/benches.py rust-extra` include `h264` with `moq-video/openh264` and `moq-video/kodecs-h264-encode`, and run `just check` and `just ci`.
- Document the `h264` bench target briefly in `bench/rust/README.md`, and post the measured baseline table (host architecture, CPU/load, confirmed OpenH264 SIMD/assembly status, wall ms/frame, fps, CPU time, and `kodecs-h264 / openh264` ratio for every decode and encode case against the 33.3 ms @ 30 fps / 16.7 ms @ 60 fps real-time budgets) in the PR description and as a comment on [#14342](https://github.com/moq-dev/moq/issues/14342).

Public API: none. Wire: none.

## Related

- [#14342](https://github.com/moq-dev/moq/issues/14342)
- [Remove C++ openh264 software decode from moq-video](/quest/0.23/video-remove-openh264-decode.md) - gated on the decode throughput measurements produced here
