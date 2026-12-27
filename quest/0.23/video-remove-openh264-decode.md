# [M] Remove C++ openh264 software decode from moq-video

## Goal

Remove Cisco `openh264` as a software H.264 decoder backend in `moq-video` (deleting `rs/moq-video/src/decode/backend/openh264.rs` and `rs/moq-video/src/decode/backend/openh264/output_order.rs` including `relabel_sps`, 1,175 LOC) and remove `"openh264"` from `moq_video::decode::NAMES` and `decode::Backend::Named("openh264")`, so pure-Rust `kodecs-h264` is the sole software H.264 decoder while `openh264` remains available for software H.264 encoding until `kodecs-h264-encode` matches its performance.

Non-goals: removing `openh264` software encoding, the `openh264` / `openh264-sys2` crates, or `LICENSE-OPENH264` (all still required by `rs/moq-video/src/encode/backend/openh264.rs`), or changing `moq-video`'s `default` feature set (tracked in [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md)).

## Plan

Decided 2026-12-26 (maintainer, `/quest-import` on [#14342](https://github.com/moq-dev/moq/issues/14342)):

- ✅ Remove C++ `openh264` software decode (`openh264.rs` + `output_order.rs` / `relabel_sps`) and `Backend::Named("openh264")` decode in `0.23` once [Benchmark kodecs-h264 vs openh264 decode and multi-threaded encode in moq-video](/quest/0.22.x/video-kodecs-h264-benchmarks.md) confirms acceptable decode performance, making pure-Rust `kodecs-h264` the sole software H.264 decoder while keeping `openh264` encode (rejected: dropping `openh264` decode in `0.22.x` as a breaking change, or dropping `openh264` encode before `kodecs-h264-encode` matches it).

### 1. Pre-check against benchmark results

Before starting the removal, confirm from the baseline recorded on [#14342](https://github.com/moq-dev/moq/issues/14342) by `/quest/0.22.x/video-kodecs-h264-benchmarks.md` that the OpenH264 comparison ran with SIMD/assembly enabled (`nasm` on `x86_64`, NEON on `aarch64`) and that `kodecs-h264` meets real-time software decode budgets across both Constrained Baseline and High-profile CABAC + B-frame streams without an unacceptable regression vs `openh264`. If the measurements show a severe regression that makes removal unsafe, stop and flag it to the maintainer rather than removing `openh264` decode blindly.

### 2. Remove openh264 decode backend (`rs/moq-video`)

- Delete `rs/moq-video/src/decode/backend/openh264.rs` (731 LOC) and `rs/moq-video/src/decode/backend/openh264/output_order.rs` (444 LOC).
- Keep `rs/moq-video/src/decode/test_data/main_poc0_64x64_pattern_5f.h264` (still used by `rs/moq-video/src/decode/backend/reorder.rs:171` and `rs/moq-video/src/decode/backend/videotoolbox/test.rs:77`); update its comment in `rs/moq-video/src/decode/conformance.rs:33-38`.
- `rs/moq-video/src/decode/backend/mod.rs`:
  - Remove `#[cfg(feature = "openh264")] mod openh264;` (`:32-33`).
  - Remove `"openh264"` from `pub const NAMES: &[&str]` (`:246`).
  - Remove the `openh264` `Candidate` from `SOFTWARE` (`:323-330`) so `Backend::Software` and `Backend::Auto` software fallback always pick `kodecs-h264` for H.264 regardless of `--features openh264`.
  - Update unit tests (`:808-825`): `Backend::Software` selects `"kodecs-h264"` even when `feature = "openh264"` is enabled, and `Backend::Named("openh264")` fails as an unknown backend.
- `rs/moq-video/src/decode/decoder.rs`:
  - Update `decode::Backend` (`:46-49`) and `decode::Config::output` (`:73`) docstrings.
  - Update unit tests (`openh264_round_trip` `:701`, progressive/interlaced refusal `:1390-1401`, `auto_prefers_hardware_over_openh264` `:1448`, and Apple/Windows tests `:1432-1862`) so software decode asserts `"kodecs-h264"` while keeping `openh264` as the software encoder helper where tests encode test streams.
- `rs/moq-video/src/decode/conformance.rs`:
  - Remove `"openh264"` from `CANDIDATES` (`:161`) and the `openh264` open check (`:187`).
  - Switch the NVDEC cross-check (`:813-822`) to compare against `"kodecs-h264"` (dropping its `feature = "openh264"` gate), and remove `"openh264"` match arms at `:909` and `:987`.
- `rs/moq-video/src/decode/consumer.rs`, `rs/moq-video/src/decode/consumer/test.rs`, `rs/moq-video/src/decode/mod.rs`, `rs/moq-video/src/decode/backend/mediafoundation.rs`, `rs/moq-video/src/lib.rs`, and `rs/moq-video/Cargo.toml`:
  - Update feature comments (`Cargo.toml:68-73, 102, 141-144`) and module/API docstrings to state `openh264` is software H.264 **encode** only and `kodecs-h264` is the sole software H.264 decoder.
- `rs/moq-video/benches/openh264.rs` and `rs/moq-video/benches/h264.rs`:
  - Update `benches/openh264.rs` comments (`decode::Backend::Software` now exercises `kodecs-h264`) and remove the `openh264` decode cases from `benches/h264.rs` while keeping `kodecs-h264` decode and the `kodecs-h264` vs `openh264` encode comparison.

### 3. Update downstream crates, tests, FFI, and bindings

Every downstream site that explicitly names `"openh264"` as a decoder or documents it as the software H.264 decoder:

- `rs/justfile:150`: update the macOS test filter if `auto_prefers_hardware_over_openh264` is renamed.
- `rs/moq-transcode`:
  - `rs/moq-transcode/src/tests/lost.rs:130`: remove `"openh264"` from `DROPPING`, leaving `["kodecs-h264"]`.
  - `rs/moq-transcode/src/tests/lost.rs:216-226` (`a_fetched_open_gop_its_decoder_cannot_start_at_is_aborted`): previously relied on `openh264` failing to start at a non-IDR keyframe; verify whether `kodecs-h264` decodes that open GOP cleanly and preserve test coverage of transcode's empty-fetch abort invariant via a group/fixture or test decoder that emits no pictures instead of deleting the coverage.
  - `rs/moq-transcode/tests/audio.rs:857`: change `decode::Backend::Named("openh264".into())` to `decode::Backend::Named("kodecs-h264".into())` (or `Backend::Software`).
- `rs/moq-cli/src/play/args.rs:158`: drop `openh264` from the `--decoder` help example.
- `rs/libmoq`:
  - `rs/libmoq/c-tests/decode-output.c:318-319`: change `.decoder = "openh264"` / `sizeof("openh264") - 1` to `"kodecs-h264"`.
  - `rs/libmoq/src/video.rs`: clarify `"openh264"` is encode-only and `"kodecs-h264"` is the software H.264 decoder.
- `rs/moq-ffi`:
  - `rs/moq-ffi/src/video.rs:141, 1013, 1479`: update the `decoder_output` unit test (`:1479`) from `Backend::Named("openh264".into())` to `Backend::Named("kodecs-h264".into())`, and update doc comments distinguishing encoder `"openh264"` from decoder `"kodecs-h264"`.
- Language wrapper docs:
  - `py/moq-rs/moq/video.py:118-119` (`DecoderOutput` docstring: `Backend.SOFTWARE()` selects `kodecs-h264`, not OpenH264).
  - `swift/Sources/Moq/Video.swift:14` (`backend: .software` uses `kodecs-h264`).
  - `go/wrapper/video/video.go:51-55` and `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/video/Video.kt:54` (distinguish `"openh264"` encode from `"kodecs-h264"` decode).
- Documentation & migration notes:
  - Update `rs/moq-video/README.md`, `rs/moq-video/MIGRATE.md`, `rs/moq-transcode/README.md`, `rs/moq-transcode/MIGRATE.md`, `rs/moq-ffi/MIGRATE.md`, and `doc/lib/rs/moq-video.md` noting the `0.23` breaking removal of `decode::Backend::Named("openh264")` (migrate to `Backend::Software` or `Backend::Named("kodecs-h264")`).

### 4. Verification

- Audit with `git grep openh264` to confirm no remaining decode path, test, or doc treats `openh264` as a decoder.
- Run `just check`, `just rs features`, `bash sh/rs/media-features.sh`, `bash sh/rs/c-tests.sh`, `just test interop --all`, and `just ci`; mark the PR title with `!`.

Public API: breaking (`"openh264"` removed from `moq_video::decode::NAMES` and rejected by `decode::Backend::Named("openh264")` across Rust, `libmoq`, `moq-ffi`, and CLI `--decoder`; `decode::Backend::Software` and `Auto` software fallback always use `kodecs-h264` for H.264). Wire: none.

## Required

- [Benchmark kodecs-h264 vs openh264 decode and multi-threaded encode in moq-video](/quest/0.22.x/video-kodecs-h264-benchmarks.md) - confirms `kodecs-h264` decode throughput is acceptable before removing OpenH264 decode

## Closes

- [#14342](https://github.com/moq-dev/moq/issues/14342)

## Related

- [Empty default features on moq-video and moq-transcode](/quest/0.23/empty-media-default-features.md) - sibling `0.23` `moq-video` Cargo feature cleanup
