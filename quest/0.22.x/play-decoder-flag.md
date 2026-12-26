# [S] Add --decoder flag to moq play

## Goal

Callers of `moq play` can select the video decoder backend with `--decoder <auto|hardware|software|NAME>` (matching `moq transcode`), including pinning a specific software backend such as `kodecs-h264` instead of letting `Backend::Software` pick OpenH264 first in release builds.

## Plan

Decided 2026-12-25 (maintainer): ✅ add `--decoder <auto|hardware|software|NAME>` on `moq play`, matching `moq transcode`, rather than `--software`/`--hardware` booleans, so callers can select a specific backend by name (such as `kodecs-h264`).

1. **Add `--decoder` to `play::Args` (`rs/moq-cli/src/play/args.rs`)**:
   - Add `pub decoder: String` with `#[usage(long, default = "auto")]` (mirroring `rs/moq-cli/src/transcode.rs:59-62`), documenting that `auto` tries hardware first, `hardware` requires hardware, `software` picks an enabled software decoder (H.264, plus VP8/VP9 when built with the `vpx` feature; no software H.265 or AV1), and a backend name selects that backend directly (`moq_video::decode::NAMES` in `rs/moq-video/src/decode/backend/mod.rs:239-249`, e.g. `nvdec`, `vaapi`, `openh264`, `kodecs-h264`, `vpx`).
   - Do **not** add `conflicts` against `--vaapi-device` or `--v4l2-decoder` (`rs/moq-cli/src/play/args.rs:159-168`): both read environment variables (`MOQ_VAAPI_DEVICE`, `MOQ_V4L2_DECODER`), and software backends already ignore `moq_video::Device` (`Drives::Own` in `rs/moq-video/src/device.rs:10-29,97-98`).
   - Map `self.decoder.as_str()` to `moq_video::decode::Backend::{Auto, Hardware, Software, Named(String)}` (`rs/moq-video/src/decode/decoder.rs:38-51`) in `Args::config` (`rs/moq-cli/src/play/args.rs:203-236`) and assign `config.video.backend`. Share or mirror the parser used by `rs/moq-cli/src/transcode.rs:255-260`.
   - In `Args::validate` (`rs/moq-cli/src/play/args.rs:253-312`), validate `--decoder` against `auto`, `hardware`, `software`, and `moq_video::decode::NAMES` (`rs/moq-video/src/decode/backend/mod.rs:239-249`), and reject `--decoder software` paired with `--video-codec h265` or `av1` (which have no software decoder), so a typo or unsupported software codec fails loud instead of being skipped as `Refusal::Skipped` (`rs/moq-watch/src/media.rs:916`) on a stream with audio.
2. **Tests (`rs/moq-cli/src/play/args/test.rs`)**:
   - Verify parsing `auto` (default), `hardware`, `software`, and named backends (e.g. `kodecs-h264`), that `Args::config` sets `config.video.backend` accordingly, that unknown backend names and `--decoder software --video-codec h265|av1` fail validation, and that `--decoder software` / `--decoder kodecs-h264` does not conflict with `--vaapi-device` / `MOQ_VAAPI_DEVICE` or `--v4l2-decoder` / `MOQ_V4L2_DECODER`.
3. **Docs and checks**:
   - Document `--decoder` for `moq play` in `doc/bin/cli/play.md`, including that software decoding covers H.264, plus VP8/VP9 when built with the `vpx` feature.
   - Run `just api-diff --deny` and `just check`.

Public API: additive CLI flag (`moq play --decoder`). Wire: none.

## Closes

- [#14151](https://github.com/moq-dev/moq/issues/14151)
