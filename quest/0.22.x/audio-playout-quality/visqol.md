# [M] Report-only ViSQOL v3 perceptual scoring on real speech and music

## Goal

Add report-only ViSQOL v3 full-band (48 kHz) perceptual scoring for real speech
and polyphonic music clips in `test/audio-quality` (browser Chromium and native
`pulse`), including MOS-floor grading semantics in
`test/audio-quality/clients/js/grade.ts`, so scores can be validated against
human listening before promoting them to regression gates.

## Plan

Decided 2026-10-20 (maintainer) and updated 2026-12-15 (maintainer,
`/quest-plan` + `/quest-advice`): ✅ unpark ViSQOL v3 into `0.22.x`, reuse the
real speech and polyphonic music clips from `verification-and-listening.md`,
and start **report-only** until alignment through stretch, skip coverage, and
correlation with human listening are proven (rejected: keeping ViSQOL parked;
enforcing MOS floors before `grade.ts` supports them and tracks listening).

- **Grader:** Use the `visqol-rs` crate (Apache-2.0, pure Rust). First verify
  it supports ViSQOL v3's 48 kHz full-band audio mode and matches the C++
  reference on its conformance set; if it only supports 16 kHz wideband speech,
  stop and propose a course change (`visqol-python` or the C++ build) under
  PR `## Waiting`.
- **Scoring mechanics:** Reuse the freely licensed 48 kHz speech and polyphonic
  music clips captured by `verification-and-listening.md`. Give perceptual
  clips dedicated rows (or exclude source pauses from silence/underrun metrics)
  because `test/audio-quality`'s `-60 dBFS` silence classifier assumes quiet
  quanta are always gaps rather than natural speech pauses. Resample AAC's
  44.1 kHz output to 48 kHz before scoring. Verify alignment across WSOLA
  stretches and score contiguous segments between skips while reporting scored
  coverage separately (time lost to skips stays graded by skip and trim
  budgets).
- **Grading semantics (`test/audio-quality/clients/js/grade.ts:66`):**
  `grade.ts` currently implements upper ceilings and exact replay values only;
  add dedicated lower-bound MOS-floor support (kept report-only in this quest,
  to be enforced once stable scheduled runs track human listening and
  [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md)
  enforces native `pulse`).

Public API: none. Wire: none.

## Required

- [Capture real-speech/music listening baseline and build post-render click detector](/quest/0.22.0/audio-playout-fixes/verification-and-listening.md) - provides the real speech/music clips and post-render PCM capture path

## Related

- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - enforces the existing tone and A/V rows in the same harness
