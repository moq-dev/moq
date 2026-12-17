# [M] moq play plays compose.json compositions

## Goal

`moq play` plays a `compose.json` composition when opted in (via CLI flag or a
`.compose` broadcast suffix): it reads the timed `compose.json` track via
`hang::compose`, opens each active source broadcast, draws the active
layout's visible `pictures` uniformly on its `canvas` (or plays audio-only when
`layouts` is omitted) on the composition's clock through each source's
`offset`, mixes each source's `sound` at its `gain`, `muted`, `pan`, and
`delay`, maps source `priority` onto moq-lite subscription priorities, and lets a viewer toggle each
toggleable source. Plain `.hang` broadcasts play as today without speculatively
subscribing to `compose.json`.

## Plan

Follow the 2026-12-02 replan decisions in
[the epic](/quest/0.22.x/layers/README.md):

- Trigger `compose.json` only on explicit opt-in (CLI flag or `.compose`
  broadcast suffix); never send a speculative `compose.json` subscribe on
  ordinary `.hang` broadcasts. Report untimed or unsupported-version
  `compose.json` tracks loudly.
- Fetch only sources used by a visible picture in the active layout or an
  unmuted `sound`, at the
  composition's priorities through moq-lite subscription priorities, and
  unsubscribe a toggled-off source. Subscriptions are per track, not per
  picture: a source shown by several pictures stays subscribed while any of them
  is on, at its source's `priority`.
- Render all drawn sources uniformly from `pictures` (supporting PiP,
  split-screen, and multiview with plain `opacity`, `crop`, and eased
  `keyframes`), and handle audio-only compositions when `layouts` is
  absent.
- Include viewer toggles and priority mapping here (decided 2026-11-09: native
  viewer controls live in `moq play`, replacing `moq-dev/studio`'s prototype
  player).
- Pick the active layout with `hang::compose::select_layout` from the
  viewport's dimensions (the first layout when there is no viewport), never
  from the fallback `catalog.json` or a picked rendition, re-selecting when the
  viewport resizes, and letterbox or pillarbox its canvas into the viewport.
  Only visible pictures in the active layout subscribe to video, and each
  picture's on-screen `rect` size drives its source's rendition selection
  (the largest visible on-screen `rect` among a source's pictures wins).
  Unmuted source audio stays subscribed and mixed across layout changes, so
  portrait viewers still hear the composed sound (per the epic's 2026-12-07
  Orientation decision, revising
  [moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)).
- Prove placement, animation, audio mixing, and timing against the epic's shared
  fixture.

## Required

- [Specify compose.json in draft-lcurley-moq-compose and hang::compose](/quest/0.22.x/layers/spec.md) - what `moq play` reads
