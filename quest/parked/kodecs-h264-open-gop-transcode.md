# [S] Decode open-GOP H.264 groups in kodecs-h264 transcodes

## Goal

After `kodecs-h264` ships recovery-point start support (`recovery_frame_cnt == 0`, skipping unreferenced leading pictures), bump `kodecs-h264` in `moq`, update the `moq-video` open-GOP conformance test and `moq-transcode` open-GOP fetch/live tests so `kodecs-h264` decodes fetched and live open-GOP groups cleanly without aborting them, keep `openh264` builds aborting open-GOP groups, and document that `openh264` limitation.

Non-goals: mid-stream fallback switching from `openh264` to `kodecs-h264` at the first non-IDR keyframe, periodic intra refresh (`recovery_frame_cnt > 0`), or modifying `openh264` internals.

## Plan

Imported 2026-12-22 from [#13197](https://github.com/moq-dev/moq/issues/13197).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13197](https://github.com/moq-dev/moq/issues/13197)): ✅ bump `kodecs` once `kodecs-h264` open-GOP recovery ships and update the two pinned tests (live + fetch) for `kodecs-h264`, while keeping `openh264` builds aborting open-GOP groups and documenting that limitation (rejected: mid-stream fallback switching from `openh264` to `kodecs-h264` at the first non-IDR keyframe; closing [#13197](https://github.com/moq-dev/moq/issues/13197)).

Verified locations on `origin/main` (`792f1317d2`), open prerequisite [#13191](https://github.com/moq-dev/moq/pull/13191), and upstream `moq-dev/kodecs`:

- `Cargo.toml:121`: workspace dependency `kodecs-h264 = "0.5.1"`, consumed by `rs/moq-video/Cargo.toml:138` (`features = ["decode", "encode"]`).
- `moq-dev/kodecs` `quest/m1/kodecs-h264/decoder/recovery.md`: upstream `[M]` quest teaching `kodecs-h264`'s decoder to latch reference loss, parse recovery point SEI (D.2.8) with `recovery_frame_cnt == 0`, start an open-GOP sequence on that non-IDR I picture, and return `Reference` for leading pictures that refer across it.
- [#13191](https://github.com/moq-dev/moq/pull/13191) (still open) adds:
  - `rs/moq-video/src/decode/test_data/open_gop_64x64_pattern_29f.h264`: 29-picture open-GOP fixture (13-picture IDR group `0..13`, then 16-picture open-GOP group starting on a non-IDR I picture at `16` with 3 leading pictures `13..16`).
  - `rs/moq-video/src/decode/conformance.rs` (`an_open_gop_loses_only_what_a_backend_cannot_start_at`): currently pins `kodecs-h264` to `new = []` (16 lost) and `flushed = 13..29` (0 lost), and `openh264` to `new = []`, `flushed = []` (16 lost).
  - `rs/moq-transcode/src/tests/lost.rs`: `a_live_open_gop_is_whole` (currently checks `kodecs-h264` from `13`, `videotoolbox` from `16`), `a_fetched_open_gop_is_whole` (currently `#[cfg(target_os = "macos")]` for `videotoolbox`), and `a_fetched_open_gop_no_decoder_starts_at_is_aborted` (currently runs over `DROPPING = ["openh264", "kodecs-h264"]`).
  - `rs/moq-video/src/decode/backend/kodecs_h264.rs`: tracks `lost` / `missing` / `keyframe_lost` when `kodecs-h264` returns `Reference` or drops a picture.

Implementation steps:

1. **Bump `kodecs-h264` in `Cargo.toml` (and `Cargo.lock`)** to the release shipping `moq-dev/kodecs` `quest/m1/kodecs-h264/decoder/recovery.md`.
2. **Verify `rs/moq-video/src/decode/backend/kodecs_h264.rs` loss accounting on open-GOP leading pictures**:
   - When joining an open GOP on a fresh or flushed decoder, leading pictures that precede the recovery point in output order and return `Reference` because they reference the prior GOP must be skipped rather than counted in `Decoder::lost()` (matching `videotoolbox` and the contract of `an_open_gop_loses_only_what_a_backend_cannot_start_at`), while genuine loss of decodable pictures still increments `lost()`.
3. **Update the pinned tests**:
   - `rs/moq-video/src/decode/conformance.rs` (`an_open_gop_loses_only_what_a_backend_cannot_start_at`): update `kodecs-h264` expectations for both fresh (`new`) and `flushed` decodes to match the released `kodecs-h264` recovery-point output (`16..29` on fresh start with `lost() == 0`; check whether `flushed` emits `13..29` or `16..29` with `lost() == 0`), keeping `openh264` pinned to `([], [])` with `16` lost.
   - `rs/moq-transcode/src/tests/lost.rs`:
     - Update `a_live_open_gop_is_whole` to expect `16..29` from `kodecs-h264`: `AGENTS.md` requires one group key to carry the same content live and fetched, so the live path must skip the leading pictures a fetch cannot decode (as `videotoolbox` does), even if a flushed decoder could still emit `13..16`.
     - Add `"kodecs-h264"` to `a_fetched_open_gop_is_whole` (so it runs on all platforms, not only macOS `videotoolbox`) expecting `(16..29, true)`.
     - Narrow `a_fetched_open_gop_no_decoder_starts_at_is_aborted` to `openh264` (keeping `openh264` aborting open-GOP groups).
4. **Document the `openh264` limitation**:
   - Add concise documentation on `rs/moq-video/src/decode/backend/openh264.rs` (and any relevant `moq-video` / `moq-transcode` decoder selection docs where `openh264` vs `kodecs-h264` is described) noting that `openh264` starts only at IDR pictures, so builds using `openh264` abort open-GOP groups.

Verification:

- Run `moq-video` conformance tests (`an_open_gop_loses_only_what_a_backend_cannot_start_at`, `a_lost_picture_is_never_silent`) and `moq-transcode` lost-picture tests (`a_live_open_gop_is_whole`, `a_fetched_open_gop_is_whole`, `a_fetched_open_gop_no_decoder_starts_at_is_aborted`) with both `kodecs-h264` and `openh264`.
- Run `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13191](https://github.com/moq-dev/moq/pull/13191) to merge (adds `open_gop_64x64_pattern_29f.h264`, `an_open_gop_loses_only_what_a_backend_cannot_start_at`, and `rs/moq-transcode/src/tests/lost.rs`)
- moq-dev/kodecs: a `kodecs-h264` release shipping `quest/m1/kodecs-h264/decoder/recovery.md` (recovery point SEI start with `recovery_frame_cnt == 0` and skipping unreferenced leading pictures); check `moq-dev/kodecs` `main` and crates.io releases

## Closes

- [#13197](https://github.com/moq-dev/moq/issues/13197)
