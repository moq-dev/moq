# [M] The watch player plays compositions

## Goal

`@moq/watch` plays a composition: it opens each child broadcast the
composition lists, draws each visible picture where and when the
composition says, on the composition's clock through the child's offset,
mixes each child's sound in at its gain, mute, pan, and delay, and lets a
viewer toggle each child the composition marks toggleable. A broadcast
without a composition plays as today.

## Plan

Fetch only children a visible picture or an unmuted sound uses, at the composition's priorities through moq-lite's
subscription priorities, and unsubscribe a toggled-off child. Match the composition's per-orientation picture placements (landscape/portrait) to the video rendition `@moq/watch` picked: when no placement exists for that orientation, fall back to drawing the main picture alone while keeping unmuted child audio subscribed and mixed (per [moq-dev/moq#10930](https://github.com/moq-dev/moq/issues/10930)), so portrait viewers still hear composed child sound. Prove placement
and timing against the epic's fixture, matching `moq play` within its
tolerance.

## Required

- [hang specifies a composition](/quest/m3/layers/spec.md) - what `@moq/watch` plays
