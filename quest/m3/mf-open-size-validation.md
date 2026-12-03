# [S] Validate unsupported frame sizes in MediaFoundation::open so Kind::Auto falls back

## Goal

`MediaFoundation::open` (`rs/moq-video/src/encode/backend/mediafoundation.rs`) rejects unsupported frame dimensions at open time (matching NVENC) so `Backend::Auto` cleanly falls back to OpenH264 instead of failing on the first `encode()` call, without breaking subsequent D3D11 device binding (`MFT_MESSAGE_SET_D3D_MANAGER`).

Non-goals: breaking public `moq-video` encoder APIs.

## Plan

Consumer: `moq-dev/studio` (`moq-dev/studio#294`, 9 failing `moq-scene` tests on Windows), tracked in [moq-dev/moq#10284](https://github.com/moq-dev/moq/issues/10284).

`MediaFoundation::open` currently defers `set_output_type()` and `set_input_type()` to `start()` on the first `encode()` call (so a first `Surface::Texture` can bind its D3D11 device first), which is past `encode::backend::open` where `Backend::Auto` chooses a fallback.

Steps:
- Validate the configured output/input dimensions inside `MediaFoundation::open` (for example using `MFT_SET_TYPE_TEST_ONLY` on `SetOutputType`/`SetInputType`, or a probe MFT/caps check) while preserving clean `MFT_MESSAGE_SET_D3D_MANAGER` binding on first `Surface::Texture` encode.
- Verify on real Windows hardware for both valid D3D11/CPU sizes and out-of-range sizes (such as tiny or oversized dimensions that must fall back to OpenH264 under `Backend::Auto`).

Public API: none. Wire: none.

## Hosts

- windows - requires Windows Media Foundation hardware MFTs to verify

## Related

- [Media Foundation adapter selection](/quest/m3/mf-encode-adapter.md) - touches `encode/backend/mediafoundation.rs`

## Closes

- [#10284](https://github.com/moq-dev/moq/issues/10284)
