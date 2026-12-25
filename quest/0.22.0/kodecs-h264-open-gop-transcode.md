# [XS] Align live kodecs-h264 open-GOP transcodes with fetched output and document openh264

## Goal

Reconcile live and fetched open-GOP H.264 output in `moq-transcode` for `kodecs-h264` so a single group key carries the same pictures (`16..29`, skipping unreferenced leading pictures a fresh fetch decoder cannot decode) whether delivered live or fetched, update `rs/moq-transcode/src/tests/lost.rs` (`a_live_open_gop_is_whole`), and document `openh264`'s IDR-only open-GOP limitation in `rs/moq-video/src/decode/backend/openh264.rs`.

Non-goals: mid-stream fallback switching from `openh264` to `kodecs-h264` at the first non-IDR keyframe, periodic intra refresh (`recovery_frame_cnt > 0`), modifying `openh264` internals, or changing `kodecs-h264` conformance tests (already updated for `kodecs-h264 0.6.0`).

## Plan

Imported 2026-12-22 from [#13197](https://github.com/moq-dev/moq/issues/13197).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13197](https://github.com/moq-dev/moq/issues/13197)): ✅ ship `kodecs-h264` open-GOP recovery and align the live + fetch tests for `kodecs-h264`, while keeping `openh264` builds aborting open-GOP groups and documenting that limitation (rejected: mid-stream fallback switching from `openh264` to `kodecs-h264` at the first non-IDR keyframe; closing [#13197](https://github.com/moq-dev/moq/issues/13197)).

Current state verified on `origin/main` (both prior waits satisfied: `kodecs-h264 0.6.0` is already in `Cargo.toml:122` and [moq-dev/moq#13191](https://github.com/moq-dev/moq/pull/13191) merged):

- `rs/moq-video/src/decode/conformance.rs:902-927` (`an_open_gop_loses_only_what_a_backend_cannot_start_at`) already verifies `kodecs-h264` produces `16..29` (`lost == 0`) on a fresh decoder and `13..29` (`lost == 0`) on a flushed decoder, while `openh264` produces `([], [])` (`lost == 16`).
- `rs/moq-transcode/src/tests/lost.rs:197-224` already verifies `a_fetched_open_gop_is_whole` passes for `"kodecs-h264"` returning `16..29` and `a_fetched_open_gop_its_decoder_cannot_start_at_is_aborted` runs only on `"openh264"`.
- Remaining gap: `rs/moq-transcode/src/tests/lost.rs:170-191` (`a_live_open_gop_is_whole`) still pins `("kodecs-h264", 13)` because a flushed `kodecs-h264` decoder keeps the prior GOP's references and emits the 3 leading pictures (`13..16`) that a fresh fetch decoder skips, violating `AGENTS.md`'s rule that one group identity carries identical content live and fetched.
- Remaining gap: `rs/moq-video/src/decode/backend/openh264.rs` does not yet note that `openh264` starts only at IDR pictures, so builds using `openh264` abort open-GOP groups.

Implementation steps:

1. **Match live and fetched `kodecs-h264` open-GOP output in `moq-transcode`**:
   - Ensure the live transcode path skips unreferenced leading pictures before the open-GOP recovery point (matching a fresh decoder's `16..29` output, as `videotoolbox` already does) so one group key carries identical frames whether delivered live or fetched.
   - Update `rs/moq-transcode/src/tests/lost.rs:170-191` (`a_live_open_gop_is_whole`) to expect `("kodecs-h264", 16)` (matching `a_fetched_open_gop_is_whole` at `:197-212`).
2. **Document the `openh264` limitation**:
   - Add a concise note to `rs/moq-video/src/decode/backend/openh264.rs` (and any relevant decoder-selection docs where `openh264` vs `kodecs-h264` is described) stating that `openh264` starts only at IDR pictures, so builds using `openh264` abort open-GOP groups.

Verification:

- Run `moq-video` conformance tests (`an_open_gop_loses_only_what_a_backend_cannot_start_at`, `a_lost_picture_is_never_silent`) and `moq-transcode` lost-picture tests (`a_live_open_gop_is_whole`, `a_fetched_open_gop_is_whole`, `a_fetched_open_gop_its_decoder_cannot_start_at_is_aborted`).
- Run `just ci`.

Public API: none. Wire: none.

## Closes

- [#13197](https://github.com/moq-dev/moq/issues/13197)
