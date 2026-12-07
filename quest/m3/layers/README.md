# Composed broadcasts

## Goal

Specify composition as an opt-in, separate timed JSON track (`compose.json`) in
`drafts/draft-lcurley-moq-compose.md` referencing independent broadcasts,
leaving `catalog.json` strictly single-program with rare updates and untouched
by composition. `moq play` and `@moq/watch` play a composition when opted in
(by caller flag/API or broadcast suffix such as `.compose`), placing pictures
and mixing sound on the composition's clock while each source stays its own
broadcast that a viewer can toggle and fetch at its own priority. Plain `.hang`
broadcasts never speculatively subscribe to `compose.json`.

This README's own work is the end-to-end proof: one shared fixture composition
(covering uniform picture placement including a non-full-bleed layout, sound
mixing with gain, mute, pan, and delay, viewer toggle, and an audio-only mix)
plays in `moq play` and `@moq/watch` with the same placement and timing within
a stated tolerance.

## Plan

Replanned 2026-12-02 (maintainer, `/quest-plan`), superseding the 2026-11-12
inline-catalog plan and closing
[moq-dev/moq#10430](https://github.com/moq-dev/moq/pull/10430):

- **Goal & shape:** ✅ opt-in, separate timed `moq-json` snapshot track named
  `compose.json` referencing independent broadcasts, with no field added to
  `catalog.json` (rejected: inline `composition` section inside `catalog.json`,
  which violated hang's rare-update catalog rule and forced parser special
  cases; dropping composition from moq). A composition broadcast can sit beside
  the broadcasts it composes (such as `show.compose` next to `show.hang`)
  without their `catalog.json` knowing about it.
- **Spec & packages:** ✅ separate draft
  `drafts/draft-lcurley-moq-compose.md` (mirroring `moq-mpegts`, `moq-e2ee`,
  and `moq-flate`), with Rust and TypeScript types in `hang::compose`
  (`rs/hang`) and `@moq/hang/compose` (`js/hang`), leaving
  `drafts/draft-lcurley-moq-hang.md` and `Catalog` untouched (rejected: keeping
  the track spec inside `draft-lcurley-moq-hang.md`; advertising through
  `json.tracks` with a schema URI; creating standalone `rs/moq-compose` and
  `js/compose` packages).
- **Discovery:** ✅ opt-in by player/caller flag or broadcast suffix (such as
  `.compose`), with no speculative `compose.json` subscribe on plain `.hang`
  broadcasts (rejected: always subscribing to `compose.json` in parallel with
  `catalog.json` on every broadcast).
- **Wire framing:** ✅ timed `moq-json` snapshot track (frame 0 full JSON,
  optional RFC 7396 merge patches within a group, compressed via transport
  DEFLATE), each frame applied at its timestamp on the broadcast clock
  (rejected: one full JSON frame per group only). An untimed `compose.json`
  track or unsupported version fails loudly on the composition.
- **Program & audio-only model:** ✅ uniform `sources` and `pictures` with
  optional `canvas` and `pictures`, so split-screen, cropped/animated main
  feeds, pure multiview directors, and audio-only mixes all use one model
  (rejected: requiring a special `program` hardcoded full-bleed behind
  `pictures`). The composition broadcast's own clock is the composition clock,
  and `catalog.json`'s `video`/`audio` sections are purely an optional fallback
  for non-compositing players.
- **Stream identity:** ✅ drop `instance`/`identity` completely from
  composition sources, consistent with
  [moq-dev/moq#9807](https://github.com/moq-dev/moq/pull/9807) (rejected:
  keeping optional `identity` inside `compose.json`).
- **Opacity & versioning:** ✅ plain numeric `opacity` (`0..=1`, default `1`)
  and starting at `version: 1` (rejected: keeping Studio's ordered
  `filters: [{ kind: "opacity", amount }]` array and `version: 2`).
- **Non-goals:** multi-angle non-layout sibling sync (handled via `sync.clock`
  and `<moq-sync>` in
  [moq-dev/moq#9688](https://github.com/moq-dev/moq/pull/9688)); frame-locked
  alpha/depth planes; breaking `catalog.json`'s single-program invariant.

Retained from earlier settled decisions:

- **Time units:** ✅ integer microseconds for all composition times (`start`,
  `offset`, `sound.delay`, `keyframes[].at`), rejecting duration strings
  ([moq-dev/moq#10430](https://github.com/moq-dev/moq/pull/10430)).
- **Clock offsets:** ✅ each source carries the composer's signed microsecond
  `offset` from its PTS onto the composition clock, updated when a source
  restarts or drifts (2026-11-12; rejected: aligning guests solely by their
  `sync.clock`).
- **Pictures & subscriptions:** ✅ placements are a list of `pictures` naming
  `sources` keys, separate from `sources`, so one broadcast can appear in
  several places while sharing one subscription (2026-11-12; rejected: one
  placement per source).
- **Audio & controls:** ✅ each source's optional `sound` carries `gain`,
  `muted`, `pan`, and `delay` (2026-11-09); each source carries `priority` and
  viewer `toggle`, with both `moq play` and `@moq/watch` implementing them
  independently from the spec and shared fixture (moq never depends on
  `moq-dev/studio`).
- **Studio ordering:** ✅ moq specifies `compose.json` v1 first and
  moq-dev/studio migrates to it
  ([moq-dev/studio#319](https://github.com/moq-dev/studio/issues/319))
  (rejected: the 2026-11-12 rule that the studio prototypes the format first
  and the spec waits on its provisional composition).

Milestone: `m3` (does not block `0.22.0`): moq-dev/studio is the named consumer,
replacing its prototype composition and player with `compose.json` v1
([moq-dev/studio#319](https://github.com/moq-dev/studio/issues/319)).

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)), newer than
the replan and carried into it:

- **Orientation:** ✅ key picture placements per orientation
  (landscape/portrait) matching the picked video rendition's aspect, with
  picture rendering falling back to the main rendition alone when no placement
  exists for that orientation while keeping unmuted source audio subscribed and
  mixed (rejected: keying placements by explicit video rendition name or
  arbitrary aspect shape). Source sound is independent of canvas orientation,
  so portrait viewers keep the composed sound from the one shared audio track
  without duplicating audio tracks or breaking single-canvas compositions. In
  the `compose.json` model, the main rendition is the composition broadcast's
  optional fallback `catalog.json` video.

## Closes

- [#10930](https://github.com/moq-dev/moq/issues/10930)
