# Headless server-side composition egress (moq compose)

## Goal

A headless Rust library (`rs/moq-compose`) and opt-in `moq compose` CLI subcommand render a `compose.json` broadcast (or dynamically discovered `@moq/room` prefix via an auto-grid `compose.json` generator) into a single standalone `.hang` broadcast using `moq-video::render` and `moq-audio::bus`, enabling 100k-viewer distribution, single-file MP4/archive recording, and RTMP/HLS/WHEP restreaming through existing exporters. Non-goals: changing the `compose.json` wire format, interactive browser studio UI, or duplicating RTMP/HLS/WHEP transport code inside `moq-compose`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`), restoring server-side composition on top of `/quest/0.22.x/layers/README.md` (after `quest/m3/studio/compose/server.md` left in `#7635`):

- ✅ Dedicated `rs/moq-compose` library crate plus `moq compose` CLI subcommand behind an opt-in `compose` Cargo feature, supporting both existing `compose.json` broadcasts and an optional `--room <prefix>` auto-grid generator that emits standard `compose.json` into the same baker (rejected: baking inside `rs/moq-transcode`; baking `compose.json` only with no room auto-grid mode). This intentionally narrows the 2026-12-02 rejection in `/quest/0.22.x/layers/README.md`: the `compose.json` wire and catalog types stay in `hang::compose` and `@moq/hang/compose` with no `js/compose` package, while the headless `wgpu` rendering and `moq-audio::bus` baking engine lives in `rs/moq-compose` parallel to `rs/moq-transcode`.
- ✅ Milestone `0.24.0` (next cycle; rejected: `0.22.x-later`).

This epic README owns the final cross-component verification and documentation once all children merge:

- Verify end-to-end that a multi-source `compose.json` broadcast and a multi-participant room prefix both bake into a standalone `.hang` broadcast that exports cleanly to MP4 (`moq export mp4`) and HLS (`moq export hls`).
- Update `doc/setup/repository.md` and `doc/bin/cli.md` to document `rs/moq-compose` and `moq compose`.
- File a follow-up issue to try and promote `moq compose`.

Public API: new `rs/moq-compose` crate and additive `moq compose` CLI subcommand (behind Cargo feature `compose`). Wire: none.

## Related

- [Composed broadcasts](/quest/0.22.x/layers/README.md) - defines `compose.json` and client-side playback
