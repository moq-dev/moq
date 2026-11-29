# [M] Refuse time-addressed subscriptions over a lite-05/06 copy

## Goal

A subscription that starts or ends at a time (a Time start or end, or a
time-bounded `Range`) over a track copied from a lite-05/06 upstream fails
with `NOT_SUPPORTED`, in Rust and JS, instead of being emulated locally. The
emulation is deleted, likely including the lite-06 branches of `Anchors`, `starts_at_keys`,
`edge_from_groups`, `fills_from_start`, `set_live_from` in
`rs/moq-net/src/model/track.rs`, `Bounds::legacy` and `Frames::floor` in
`rs/moq-net/src/lite/publisher.rs`, the `resolves_start` / `has_largest` /
`resolves_anchors` / `has_ranges` branches they need, and their JS mirrors.

Live subscriptions over lite-05/06 copies and everything over lite-07 copies
keep working unchanged. Re-keyed lite-05/06 copies already refuse by-key
history as Live Only ([Key groups by frame 0](/quest/m2/group-frame-timestamps.md));
this quest adds time-addressed requests to that refusal.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on legacy lite support):

- ✅ Refuse time-addressed subscriptions over lite-05/06 copies (rejected: keep
  emulating them). The lite-06 wire cannot express them, they arrived in
  November ([moq-dev/moq#9316](https://github.com/moq-dev/moq/pull/9316),
  [moq-dev/moq#9228](https://github.com/moq-dev/moq/pull/9228)) and no released
  client sends them, and their emulation has cost repeated fixes
  ([moq-dev/moq#9537](https://github.com/moq-dev/moq/pull/9537),
  [moq-dev/moq#8563](https://github.com/moq-dev/moq/pull/8563),
  [moq-dev/moq#9266](https://github.com/moq-dev/moq/pull/9266)). This matches
  the Live Only rule [Key groups by frame 0](/quest/m2/group-frame-timestamps.md)
  applies to re-keyed legacy copies; reuse its `NOT_SUPPORTED` and Live Only
  plumbing rather than adding a second refusal path.
- ✅ m2, before the cut (rejected: m3). Once lite-07 is the default, landing
  before 0.22 means the emulation never ships, so no 0.22 user loses it later.
- Start after lite-07 is the default ([Finalize moq-lite-07](/quest/m2/lite07-finalize.md)):
  until then main's own sessions speak lite-06, and refusing these
  would break current clients.

Check `/verify-subscribe` and `/verify-resume` if the anchor removal touches
start resolution or resume. Report the lines removed in Rust and JS.

Public API: none removed; a time-addressed subscription over a lite-05/06 copy now
fails with `NOT_SUPPORTED`. Wire: none.

## Required

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes lite-07 the default, so only released peers still speak lite-06
- [Key groups by frame 0](/quest/m2/group-frame-timestamps.md) - adds the request-scoped `NOT_SUPPORTED` (0x30) stream error in the draft, Rust and JS ([moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848)), and the Live Only refusal this reuses
