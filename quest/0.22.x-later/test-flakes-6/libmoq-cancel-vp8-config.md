# [XS] Fix libmoq decoders_cancel_while_resolving_a_sibling VP8 config race

## Goal

`libmoq test::decoders_cancel_while_resolving_a_sibling` passes deterministically on macOS and Linux without failing with `-44` (`MOQ_ERROR_UNSUPPORTED_CONFIG`).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10824](https://github.com/moq-dev/moq/issues/10824) (auto-planned per the standing flake rule).

Root cause verified on `main`: `rs/libmoq/src/test.rs:6740` builds a test catalog with `VideoCodec::VP8`, while `rs/libmoq/Cargo.toml` enables `openh264` in dev-dependencies and no software VP8 decoder. `moq_video::decode::consumer::Reader::open` (`rs/moq-video/src/decode/consumer.rs:405-435`) validates `Sink::open` before waiting on `binding.subscribe("./missing")`, so hosts without hardware VP8 reject the codec immediately with `MOQ_ERROR_UNSUPPORTED_CONFIG` (`-44`), racing `moq_decode_video_cancel`.

Fix:
- Reproduce `cargo nextest run -p libmoq decoders_cancel_while_resolving_a_sibling` (deterministically on macOS, ~1/3 on Linux).
- Switch the test's rendition codec to `H264` (always backed by `openh264` in dev-dependencies) so `Sink::open` succeeds and the decoder deterministically blocks on sibling resolution until cancelled. Keep fail-fast codec validation in `Reader::open`.

Public API: none. Wire: none.

## Closes

- [#10824](https://github.com/moq-dev/moq/issues/10824)
