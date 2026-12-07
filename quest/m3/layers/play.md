# [M] moq play plays compose.json compositions

## Goal

`moq play` plays a `compose.json` composition when opted in (via CLI flag or a
`.compose` broadcast suffix): it reads the timed `compose.json` track via
`hang::compose`, opens each active source broadcast, draws visible `pictures`
uniformly on `canvas` (or plays audio-only when `canvas` and `pictures` are
omitted) on the composition's clock through each source's `offset`, mixes each
source's `sound` at its `gain`, `muted`, `pan`, and `delay`, maps source
`priority` onto moq-lite subscription priorities, and lets a viewer toggle each
toggleable source. Plain `.hang` broadcasts play as today without speculatively
subscribing to `compose.json`.

## Plan

Follow the 2026-12-02 replan decisions in
[the epic](/quest/m3/layers/README.md):

- Trigger `compose.json` only on explicit opt-in (CLI flag or `.compose`
  broadcast suffix); never send a speculative `compose.json` subscribe on
  ordinary `.hang` broadcasts. Report untimed or unsupported-version
  `compose.json` tracks loudly.
- Fetch only sources used by a visible picture or an unmuted `sound`, at the
  composition's priorities through moq-lite subscription priorities, and
  unsubscribe a toggled-off source. Subscriptions are per track, not per
  picture: a source shown by several pictures stays subscribed while any of them
  is on, at the highest priority among them.
- Render all drawn sources uniformly from `pictures` (supporting PiP,
  split-screen, and multiview with plain `opacity`, `crop`, and eased
  `keyframes`), and handle audio-only compositions when `canvas`/`pictures` are
  absent.
- Include viewer toggles and priority mapping here (decided 2026-11-09: native
  viewer controls live in `moq play`, replacing `moq-dev/studio`'s prototype
  player).
- Match per-orientation picture placements (landscape/portrait) to the video
  rendition `moq play` picked: when no placement exists for that orientation, fall
  back to drawing the main rendition (the composition's fallback
  `catalog.json` video) alone while keeping unmuted source audio subscribed and
  mixed (per [moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)),
  so portrait viewers still hear the composed sound.
- Prove placement, animation, audio mixing, and timing against the epic's shared
  fixture.

## Required

- [Specify compose.json in draft-lcurley-moq-compose and hang::compose](/quest/m3/layers/spec.md) - what `moq play` reads
