# [M] The watch player plays compose.json compositions

## Goal

`@moq/watch` plays a `compose.json` composition when opted in (via explicit
player option/attribute or a `.compose` broadcast suffix): it reads the timed
`compose.json` track via `@moq/hang/compose`, opens each active source
broadcast, draws visible `pictures` uniformly on `canvas` (or plays audio-only
when `canvas` and `pictures` are omitted) on the composition's clock through
each source's `offset`, mixes each source's `sound` at its `gain`, `muted`,
`pan`, and `delay`, maps source `priority` onto moq-lite subscription
priorities, and lets a viewer toggle each toggleable source. Plain `.hang`
broadcasts play as today without speculatively subscribing to `compose.json`.

## Plan

Follow the 2026-12-02 replan decisions in
[the epic](/quest/m3/layers/README.md):

- Trigger `compose.json` only on explicit opt-in (player option/attribute or
  `.compose` broadcast suffix); never send a speculative `compose.json`
  subscribe on ordinary `.hang` broadcasts. Report untimed or
  unsupported-version `compose.json` tracks loudly.
- Fetch only sources used by a visible picture or an unmuted `sound`, at the
  composition's priorities through moq-lite subscription priorities, and
  unsubscribe a toggled-off source. Multiple pictures naming one source share
  one subscription at the highest active priority.
- Render all drawn sources uniformly from `pictures` (supporting PiP,
  split-screen, and multiview with plain `opacity`, `crop`, and eased
  `keyframes`), and handle audio-only compositions when `canvas`/`pictures` are
  absent.
- Match per-orientation picture placements (landscape/portrait) to the video
  rendition `@moq/watch` picked: when no placement exists for that orientation, fall
  back to drawing the main rendition (the composition's fallback
  `catalog.json` video) alone while keeping unmuted source audio subscribed and
  mixed (per [moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)),
  so portrait viewers still hear the composed sound.
- Show `.compose` broadcasts in the watch inspector: its announcement filter in
  `demo/web/src/index.ts` keeps only `.hang` and `.msf`, so accept `.compose`
  there and name it in `demo/web/src/watch.html`'s help text.
- Prove placement, animation, audio mixing, and timing against the epic's shared
  fixture, matching `moq play` within its tolerance.

## Required

- [Specify compose.json in draft-lcurley-moq-compose and hang::compose](/quest/m3/layers/spec.md) - what `@moq/watch` reads
