# [S] Add stereo pan to @moq/watch and headless controls to @moq/room Member

## Goal

Add optional stereo panning to `@moq/watch` `Audio.Emitter` and `Player`, and expose per-member `visible`, `target`, and `pan` signals on `@moq/room` `Member` so headless and custom-compositor apps can use `Room` and `Member` directly without rebuilding per-participant pipelines or duplicating gain/fade Web Audio graphs.

Non-goals: serving `hang/user.json` metadata on `Local.screen.broadcast` (dropped: `Remote.user` already carries the user name from the camera while a screen share runs, and calling `Metadata.serve` on `screen.broadcast` by default would throw in existing apps that already serve screen metadata), room-wide `RoomProps` defaults for per-tile settings, making `pan` required in `0.22` (deferred to `0.23`), or wire changes.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13843](https://github.com/moq-dev/moq/issues/13843)):
- ✅ Add optional stereo `pan` on `@moq/watch` `Audio.Emitter` and `Player` plus writable per-member `visible`, `target`, and `pan` signals on `@moq/room` `Member`, and drop screen user metadata on `Local.screen.broadcast` (`Remote.user` already prefers the camera broadcast and falls back to screen in `js/room/src/remote.ts:171-186`; calling `Metadata.serve` on `screen.broadcast` by default would throw on the `servedBroadcasts` guard in `js/room/src/metadata.ts:173-175` in `moq-dev/hang.live`'s existing setup) (rejected: serving optional/derived user metadata on `Local.screen.broadcast`; placing per-tile `visible`/`target`/`pan` options on room-wide `RoomProps`).

Verified state on `main` (`8844d4db4a`):
- `js/watch/src/audio/emitter.ts:10-22, 54-110`: `EmitterInput` has `volume`, `muted`, and `paused`. `Emitter` creates a `GainNode` off `decoder.out.root`, connects `root -> gain -> destination` (disconnecting after `MUTE` + `baseLatency` when disabled), and ramps `gain.gain` linearly over `FADE` (200 ms) / `MUTE` (5 ms) with cancel-and-hold cleanup.
- `js/watch/src/player.ts:62-75, 193-199, 275-287`: `PlayerInput["audio"]` has `target`, `volume`, `muted`, and `priority` and constructs `new Audio.Emitter({ decoder, volume, muted, paused })`. `PlayerInput["video"]` already accepts `target`, `canvas`, `visible`, `backend`, and `priority`.
- `js/watch/src/video/renderer.ts:19-33, 120-141`: `Video.Renderer` defaults `visible` to `"20%"`, which returns `visible = false` when `canvas` is `undefined`, while `visible: "always"` downloads video without a canvas for custom compositors.
- `js/room/src/remote.ts:36-88`: `Member` exposes writable `canvas`, `muted`, and `volume` signals and constructs `Watch.Player` with `video: { canvas: this.canvas }` and `audio: { muted: this.muted, volume: this.volume }`, leaving `video.visible`, `video.target`, and `audio.pan` unreachable.
- `js/room/src/local.ts:378-379` and `js/room/src/metadata.ts:154-175`: `Local` calls `Metadata.serve(cameraBroadcast, ...)` only, and `serve()` throws if called twice on the same `Publish.Broadcast`.

Implementation guidance:
- **`@moq/watch` `Audio.Emitter` and `Player` stereo pan (`js/watch/src/audio/emitter.ts`, `js/watch/src/player.ts`)**:
  - Add optional `pan?: Getter<number | undefined>` on `EmitterInput` and `PlayerInput["audio"]` (kept optional so the change stays additive under `just api-diff --deny` while `version.json` `phase = "additive"`). Initialize `pan: getter<number | undefined>(props?.pan)` on `Emitter.in` and `Player.in.audio`, and pass `pan: this.in.audio.pan` into `new Audio.Emitter(...)`.
  - Semantics (no sentinel value): `undefined` means no `StereoPannerNode` is created (`root -> gain -> destination`, zero panner overhead and unity mono gain); a finite number in `[-1, 1]` (clamped to `[-1, 1]`) inserts a `StereoPannerNode` between `gain` and `destination` (`root -> gain -> panner -> destination`). Document that Web Audio's equal-power `StereoPannerNode` at `pan = 0` applies ~3 dB mono attenuation, which is intentionally distinct from `pan = undefined`.
  - Allocate and remove the `StereoPannerNode` reactively when `pan` transitions between `undefined` and defined (seeding `pan` without subscribing when creating the node, like `GainNode`), keep the existing mute-disconnect timer on the tail node connected to `root.context.destination`, and ramp `panner.pan` changes linearly over `FADE` with the same cancel-and-hold cleanup used for `gain.gain`.
  - `pan` can become a required field in `0.23` alongside [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md), and the planned shared audio mixer (`quest/0.24/browser-shared-audio-mixer.md` in [moq-dev/moq#13840](https://github.com/moq-dev/moq/pull/13840)) should carry declared `pan` forward when replacing per-emitter `GainNode`s.
- **`@moq/room` `Member` per-member signals (`js/room/src/remote.ts`)**:
  - Add writable per-member signals on `Member` beside `canvas`, `muted`, and `volume`:
    - `readonly visible = new Signal<Watch.Video.Visible>("20%")` (preserves the safe default that without a `canvas`, no video downloads; custom compositors set `member.visible.set("always")`)
    - `readonly target = new Signal<Watch.Video.Target | undefined>(undefined)`
    - `readonly pan = new Signal<number | undefined>(undefined)`
  - Keep these per-member on `Member` rather than room-wide on `RoomProps` because they vary per tile.
  - Pass them through to `Watch.Player`: `video: { canvas: this.canvas, visible: this.visible, target: this.target }` and `audio: { muted: this.muted, volume: this.volume, pan: this.pan }`.
- **Tests, docs, and API snapshots**:
  - Extend `js/watch/src/audio/emitter.test.ts` with deterministic `Manual` clock tests covering `pan: undefined` (no `StereoPannerNode` allocated, `gain -> destination`), `pan: 0` (allocates `StereoPannerNode` at `0`), non-zero panning and clamping to `[-1, 1]`, smooth linear ramping with cancel-and-hold on mid-ramp updates, toggling between `undefined` and defined, and disconnect/cleanup on mute and close.
  - Add unit tests in `js/room/src/` covering `Member`'s `visible`, `target`, and `pan` defaults and reactive pass-through to `member.player.in.video.{visible,target}` and `member.player.in.audio.pan`, verifying that an unset `canvas` under the default `visible` does not download video while `visible.set("always")` enables headless playback.
  - Update `doc/lib/js/watch.md` and `doc/lib/js/room.md` for `audio.pan` (`undefined` vs `0` semantics) and `Member`'s `visible`, `target`, and `pan` signals.
  - Regenerate `js/watch/api/index.api.md` and `js/room/api/index.api.md` via `just js fix`, and run `just api-diff --deny` and `just check`.
- **Downstream follow-up**:
  - Update `moq-dev/hang.live`'s `adopt-moq-room-audio-hooks` quest for the dropped screen user metadata and the per-member `Member.{visible,target,pan}` signal shape.

Public API: additive (optional `pan?: Getter<number | undefined>` on `@moq/watch` `Audio.EmitterInput` and `PlayerInput["audio"]`; writable `visible`, `target`, and `pan` signals on `@moq/room` `Member`). Wire: none.

## Related

- [Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room](/quest/0.23/js-telemetry-fields-required.md) - `pan` can drop `?` and become required alongside the other `0.22.x` additive fields in `0.23`
- [moq-dev/moq#13840](https://github.com/moq-dev/moq/pull/13840) - plans `quest/0.24/browser-shared-audio-mixer.md`, which should carry declared audio `pan` forward into the shared mixer

## Closes

- [#13843](https://github.com/moq-dev/moq/issues/13843)
