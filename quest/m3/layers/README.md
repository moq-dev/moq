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
(covering uniform picture placement including a non-full-bleed layout,
multi-layout selection where landscape and portrait viewports pick different
`layouts` entries while unmuted source audio stays mixed, sound mixing with
gain, mute, pan, and delay, viewer toggle, and an audio-only mix) plays in
`moq play` and `@moq/watch` with the same layout choice, placement, and timing
within a stated tolerance.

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
- **Program & audio-only model:** ✅ uniform `sources` and `pictures` (now
  inside optional `layouts`, per the 2026-12-07 Orientation decision below),
  so split-screen, cropped/animated main feeds, pure multiview directors, and
  audio-only mixes all use one model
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
[moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)) and revised
2026-12-07 (maintainer, after `/quest-advice` on
[moq-dev/moq#10449](https://github.com/moq-dev/moq/pull/10449#issuecomment-7498673351)),
newer than the replan and carried into it:

- **Orientation:** ✅ an ordered, aspect-matched `layouts` array: `compose.json`
  v1 replaces the top-level `canvas`/`pictures` with optional
  `layouts: [{ canvas, pictures? }, ...]` (omitted for audio-only), where each
  layout requires `canvas`, so pictures without a canvas are unrepresentable.
  The viewer picks the layout whose canvas aspect best fits its viewport,
  maximizing `min(a_L/a_V, a_V/a_L)` compared by exact integer
  cross-multiplication so Rust and JS agree bit for bit; the first entry wins
  ties and is used when there is no viewport. Selection never reads the
  fallback `catalog.json`. A single layout is letterboxed or pillarboxed to fit,
  and a main-only portrait view is just a one-picture portrait layout. Only
  visible pictures in the active layout subscribe to video, each picture's
  `rect` drives its source's rendition selection, and unmuted source audio stays
  subscribed and mixed across layout changes. This supersedes #10930's "match
  the picked video rendition's aspect" and "fall back to the main rendition"
  wording (rejected: optional `portrait: { canvas, pictures }` beside a default
  layout; a keyed `layouts: { landscape?, portrait? }` map; deferring
  orientation past v1; keying placements by video rendition name; orientation
  from the fallback `catalog.json` rendition). Source sound is independent of
  the active layout, so portrait viewers keep the composed sound from the one
  shared audio track.

## Closes

- [#10930](https://github.com/moq-dev/moq/issues/10930)
