# Audio playout quality

## Goal

Stage perceptual scoring and real-platform audio verification after the
`0.22.0` playout fixes and listening baseline land: add report-only ViSQOL v3
scoring on real speech and music, verify Safari/iOS resampling, Bluetooth
transitions, and native A/V lip sync, and expand to Firefox QUIC, desktop
native backends, and long-soak/bufferbloat/failover coverage. Non-goals:
speculative PLC, comfort-noise shaping, or music-WSOLA changes before the
`0.22.0` listening baseline demonstrates a need; FFI/mobile playout exposure
(`/quest/0.22.x/media-transport-bench/watch-crate.md`); or breaking API/wire changes.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` + `/quest-advice`): ✅ keep
`0.22.x` focused on staged real-platform verification and report-only ViSQOL
reusing the `0.22.0` captured speech/music clips, prioritizing Safari/iOS,
Bluetooth transitions, and native A/V before broader Firefox/hardware/soak
coverage, and leaving any PLC or comfort-noise/WSOLA DSP work to follow-up
planning triggered by the `0.22.0` listening checkpoint issue (rejected:
committing to `stray` PLC prototyping or comfort-noise shaping before listening;
enforcing ViSQOL floors before `grade.ts` supports MOS floors and tracks human
listening).

Public API: none. Wire: none.
