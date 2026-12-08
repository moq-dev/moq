# [M] @moq/watch: eliminate ~200 ms video freeze when unmuting mid-playback

## Goal

Eliminate the ~200 ms video freeze when unmuting an already-playing
`<moq-watch>` mid-playback so muted-preview unmutes stay visually smooth.

Non-goals: adding latency to muted/video-only playback or rewriting native
`moq play` (record any shared `audio-jitter.md` rule change for native parity
in [audio-playout-library](/quest/m3/audio-playout-library.md)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10793](https://github.com/moq-dev/moq/issues/10793)): ✅ seed
audio's `Jitter` estimator from video's already-measured path jitter on the
same broadcast and slew upward `Sync` delay steps smoothly (e.g. a small
gradual slowdown over ~1 s instead of a hard ~200 ms freeze), updating
`doc/concept/audio-jitter.md` (rejected: letting unmuted audio join at video's
delay without bumping `Sync`, which risks initial audio glitches when
`ring.output` exceeds video delay; seeding jitter alone without slewing, which
still freezes video by `ring.output + frame` ~50-120 ms).

Guidance:

- Root cause verified across `js/watch/src/audio/emitter.ts:60-63`,
  `js/watch/src/audio/decoder.ts:254-267,984,1052-1059`,
  `js/hang/src/container/jitter.ts:40,93,277-284`, and
  `js/watch/src/sync.ts:374,397,560-576`:
  - While muted, `Audio.Decoder` retires (`#measured = undefined`) so only
    video drives `Sync` (`sync.out.delay` settles to ~20-33 ms).
  - On unmute, `Audio.Decoder` opens a fresh `Container.Consumer` whose
    `Jitter` starts from a 100 ms cold-start prior and adds `ring.output`
    latency (~20-100 ms), instantaneously jumping `sync.out.delay` by ~150-200
    ms. `Clock.wait()` wakes on `out.delay.changed` and parks video frames for
    the full step (~209 ms in Chromium, exceeding WebRTC's freeze threshold).
- Seed a newly started audio `Jitter` estimator from the broadcast's active
  video path jitter estimate (removing the cold-start prior jump on first
  unmute).
- Slew upward `Sync` delay steps gradually so video slows slightly over ~1 s
  instead of freezing when a newly unmuted track (or `ring.output`) raises the
  shared target delay. Update `doc/concept/audio-jitter.md` (currently lines
  517-622 specify `playout = max` with no rise limiter) to document the
  bounded rise slew and note native parity for
  [audio-playout-library](/quest/m3/audio-playout-library.md).
- Add a unit/replay test in `js/watch/src/` verifying that unmuting after
  steady muted video playback produces no video frame interval freeze while
  converging smoothly onto the shared A/V playout delay.

Public API: none. Wire: none.

## Closes

- [#10793](https://github.com/moq-dev/moq/issues/10793)

## Related

- [Native audio playout is a library](/quest/m3/audio-playout-library.md) - native playout follows `doc/concept/audio-jitter.md`
