# [S] Fix zero-delay TS export clock acquisition for 96 kHz one-frame-per-group AAC

## Goal

Fix zero-delay MPEG-TS export clock acquisition and slot laying in `moq-mux` for sub-25 ms one-frame-per-group audio cadences (such as 96 kHz AAC-LC) so every frame emits on time with zero drops, pinned by a regression test.

Non-goals: changing non-zero export delay scheduling or MPEG-TS mux rate floor formulas outside the sub-slot clock acquisition bug.

## Plan

Context: on `main` (`375245005c`), zero-delay `moq export ts` (`Export::new(.., Duration::ZERO)`) of 96 kHz AAC-LC stereo (`ASC 0x10 0x10`, `Container::Legacy`, 4 Mb/s catalog `mux_rate`) drops most frames (`export.dropped() == 133`, `access_units(&out) == 0` over 200 frames of 540 B spaced 1024/96000 s ≈ 10.67 ms apart) when every frame is written in its own group (`keyframe: true`, followed by `cut(None)` and `poll_frames`). Both 48 kHz (21.3 ms cadence) and 96 kHz with a two-frame opening group emit without drops, pointing to clock acquisition / initial slot laying at `Duration::ZERO` on a sub-25 ms single-frame-per-group cadence.

Steps:
- Reproduce the failure first in `rs/moq-mux/src/container/ts/export_test.rs` under paused time (96 kHz AAC-LC stereo, `ASC 0x10 0x10`, `Container::Legacy`, 4 Mb/s `mux_rate`, `Duration::ZERO`, 200 × 540 B single-frame groups with `cut(None)`).
- Diagnose and fix clock acquisition and slot laying in `rs/moq-mux/src/container/ts/export.rs` so single-frame-per-group sub-25 ms audio at zero delay acquires the clock cleanly and emits every access unit on time (`export.dropped() == 0`).
- Remove any two-frame opening workaround in `a_zero_delay_aac_floor_fits_96_khz_frames_past_the_declared_bitrate` (from `#12313`) if present and superseded by the fix.
- Verify with `just test rs` on `moq-mux` and `just ci`.

Public API: none (bug fix). Wire: none.

## Closes

- [#12420](https://github.com/moq-dev/moq/issues/12420)

## Related

- [#12391](https://github.com/moq-dev/moq/issues/12391) - sibling group-per-frame TS export decode-deadline regression on VBR sources
