# [M] Dynamic room auto-grid compose.json generator in rs/moq-compose

## Goal

`rs/moq-compose` provides an announcement- and catalog-driven room composer that watches a room path prefix (`{identity}/camera` or `{identity}/camera.hang`, and `{identity}/screen` or `{identity}/screen.hang`, matching `@moq/room` and `hang.live`), follows each broadcast's `catalog.json` for live video availability, computes deterministic responsive grid and screen-share stage layouts as participants join, leave, or toggle video/screen, emits standard `compose.json` snapshots into the baker (and optionally publishes them on a caller-provided `.compose` broadcast), and produces one mixed `.hang` output broadcast. Non-goals: changing `@moq/room`'s announcement conventions or adding room moderation/auth logic.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ generate standard `compose.json` frames from room announcements and source catalogs and feed them into the same `moq-compose` baker pipeline rather than building a second room-only rendering loop (rejected: skipping room auto-grid mode).

- Add a `room` module in `rs/moq-compose` that follows announcements beneath a given prefix on an `Origin::Consumer`, accepting both suffixed (`{identity}/camera.hang`, `{identity}/screen.hang`) and suffixless (`{identity}/camera`, `{identity}/screen`) broadcasts (matching `@moq/room` and `hang.live`), retaining each participant slot's exact announced path and ignoring hidden `.`-prefixed paths and `.echo` broadcasts.
- Use announcements for participant membership and subscribe to each announced source's `catalog.json` to track live enabled video and audio renditions, so turning off a camera while keeping the microphone active removes that participant's video tile from the layout immediately while keeping their audio mixed.
- Support two clean layout modes via `#[non_exhaustive]` `room::Config`: balanced tile grid (`Grid`) and stage-plus-strip when a screen share has enabled video (`Stage`, default), preserving aspect ratios without clipping and mixing all active participants' audio equally on the `moq-audio::bus`.
- Keep the generated `compose.json` internal to the baker by default so the baked output stays a plain `.hang` broadcast, with an optional separate output producer if a host also wants to publish the live `.compose` track for native MoQ clients.
- Add unit tests covering suffixed and suffixless room paths, 0 -> 1 -> 4 -> 9 participant grid geometry, camera-off / audio-only catalog transitions, screen-share stage promotion/demotion, participant disconnect cleanup, and audio mix membership.

Public API: additive `moq_compose::room` module. Wire: none.

## Required

- [Headless rs/moq-compose library baking compose.json into a .hang broadcast](/quest/0.24.0/moq-compose/baker.md) - the baker pipeline that renders generated `compose.json` snapshots
