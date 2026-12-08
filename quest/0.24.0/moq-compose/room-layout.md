# [M] Dynamic room auto-grid compose.json generator in rs/moq-compose

## Goal

`rs/moq-compose` provides an announcement-driven room composer that watches a room path prefix (`{identity}/camera.hang` and `{identity}/screen.hang`, matching `@moq/room`), computes deterministic responsive grid and screen-share stage layouts as participants join, leave, or toggle video/screen, emits standard `compose.json` snapshots into the baker (and optionally publishes them on a caller-provided `.compose` broadcast), and produces one mixed `.hang` output broadcast. Non-goals: changing `@moq/room`'s announcement conventions or adding room moderation/auth logic.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ generate standard `compose.json` frames from room announcements and feed them into the same `moq-compose` baker pipeline rather than building a second room-only rendering loop (rejected: skipping room auto-grid mode).

- Add a `room` module in `rs/moq-compose` that follows announcements beneath a given prefix on an `Origin::Consumer`, tracks `{identity}/camera.hang` and `{identity}/screen.hang` broadcasts (ignoring hidden `.`-prefixed paths and `.echo` broadcasts), and recomputes a deterministic `hang::compose` snapshot whenever participants join, leave, or change screen-share state.
- Support two clean layout modes via `#[non_exhaustive]` `room::Config`: balanced tile grid (`Grid`) and stage-plus-strip when a screen share is active (`Stage`, default), preserving aspect ratios without clipping and mixing all active participants' audio equally on the `moq-audio::bus`.
- Keep the generated `compose.json` internal to the baker by default so the baked output stays a plain `.hang` broadcast, with an optional separate output producer if a host also wants to publish the live `.compose` track for native MoQ clients.
- Add unit tests covering 0 -> 1 -> 4 -> 9 participant grid geometry, screen-share stage promotion/demotion, participant disconnect cleanup, and audio mix membership.

Public API: additive `moq_compose::room` module. Wire: none.

## Required

- [Headless rs/moq-compose library baking compose.json into a .hang broadcast](/quest/0.24.0/moq-compose/baker.md) - the baker pipeline that renders generated `compose.json` snapshots
