# [L] Headless rs/moq-compose library baking compose.json into a .hang broadcast

## Goal

`rs/moq-compose` consumes a `compose.json` broadcast via `hang::compose`, subscribes only to sources referenced by visible pictures in the selected layout or unmuted sound entries, composites video on GPU (`moq-video::render` with hardware GPU or lavapipe software Vulkan fallback) and mixes audio (`moq-audio::bus` with gain, mute, pan, and delay), encodes via `moq-video` and `moq-audio`, and publishes one standalone `.hang` broadcast with its own fresh publisher identity and wall-clock epoch. Non-goals: CLI wiring (owned by `cli.md`), dynamic room layout generation (owned by `room-layout.md`), or custom RTMP/HLS/WHEP transport code.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ create `rs/moq-compose` parallel to `rs/moq-transcode` and `rs/moq-archive` so `wgpu` rendering and audio bus mixing stay out of `hang`, `moq-mux`, and `moq-transcode` (rejected: putting composition baking inside `rs/moq-transcode`). This narrows the 2026-12-02 rejection in `/quest/m3/layers/README.md`: `compose.json` schema types remain in `hang::compose`, while the server-side baker gets its own crate.

- Model the baker after `rs/moq-transcode`: `Baker::new(source, output, config)` + `run(self)` with `#[non_exhaustive]` `Config` (target canvas size/layout selection, framerate, video codec/bitrate, audio codec/bitrate, GPU/software device selection).
- Read timed `compose.json` snapshots via `hang::compose`, subscribe dynamically to active sources (picking each source's rendition by its largest visible on-screen `rect`, unsubscribing hidden/muted sources cleanly), align frames onto the composition clock via each source's signed microsecond `offset`, composite visible `pictures` (opacity, crop, eased keyframes, letterbox/pillarbox) offscreen via `moq-video::render`, and mix unmuted audio via `moq-audio::bus`.
- Publish the baked video and audio as a plain standalone `.hang` broadcast under the caller-provided `output` producer with a fresh identity (never republishing the input sources' paths or mixing `compose.json` into a `.hang` output).
- Verify headlessly with software Vulkan (lavapipe) and mocked clocks against the shared composition fixture from `/quest/m3/layers/README.md`, checking pixel placement, opacity, audio mix levels, source join/leave, and clean shutdown.

Public API: new `rs/moq-compose` crate (additive). Wire: none.

## Waiting

- moq-dev/moq: [Specify compose.json](/quest/m3/layers/spec.md) merges `hang::compose` and `drafts/draft-lcurley-moq-compose.md` (tracked under `Waiting` rather than `Required` only because legacy `quest/m3/` currently sorts after `0.24.0` until `resplit-milestones` migrates `layers/`; replace with `Required` once `layers/spec.md` moves to a milestone at or before `0.24.0`). Check: `rs/hang/src/compose` (or `hang::compose` export) and `drafts/draft-lcurley-moq-compose.md` exist on `main`.

## Related

- [Composed broadcasts](/quest/m3/layers/README.md) - shared fixture and layout selection contract
- [moq play plays compose.json compositions](/quest/m3/layers/play.md) - shares layout and audio mixing semantics on the native client side
