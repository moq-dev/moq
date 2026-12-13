# [M] Expose player grant, feedback counters, audio jitter, and broadcast renditions for health HUDs

## Goal

Applications building adaptive-bitrate and health inspector overlays (such as `hang.live`'s Network X-Ray HUD) can read `Watch.Player`'s downlink grant and per-rendition feedback counters, `Watch.Audio.Decoder`'s measured ingress jitter, `Publish.Broadcast`'s registered renditions (and their stats), and pass `stats`/`probe`/`sample`/`echoPath` through `@moq/room`'s `Local`, all additively in `0.22.x`.

## Plan

Note: `@moq/hang` already exports `Health` (`export * as Health from "./health.ts"` in `js/hang/src/index.ts`), so only the remaining three telemetry gaps need changes.

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11492](https://github.com/moq-dev/moq/issues/11492)):
- ✅ Expose raw telemetry building blocks (`Watch.Player.out.grant`, `Watch.Player.feedback()` returning per-rendition received counters so callers pair with their connection `probe`/`sample` for `Hang.Health.viewer`, `Watch.Audio.Decoder.out.jitter` exposing ingress `#measured`, `Publish.Broadcast.out.renditions`, and `Room.LocalProps` passthrough for `stats`/`probe`/`sample`/`echoPath`) rather than baking periodic health grading or transport inputs into `Watch.Player` / `Room.Local` (rejected: adding `probe`/`sample` inputs to `Watch.Player`; built-in periodic graded `health` signal on `Player`/`Local`; closing).

Implementation guidance:

- **`@moq/watch` (`js/watch/src/player.ts`, `js/watch/src/audio/decoder.ts`)**:
  - Add `PlayerOutput` (`readonly out: Readonlys<PlayerOutput>`) on `Watch.Player` exposing `grant: Getter<number | undefined>` backed by `holdViewer(...)`.
  - Add public `feedback(): Record<string, Hang.Echo.Rendition>` (or `Echo.SnapshotInput["renditions"]`, matching `Watch.Echo`'s aggregation over `this.video.feedback(base)` and `this.audio.feedback(base)` using `this.broadcast.in.name.peek()`) on `Watch.Player` so viewers can feed `Hang.Health.viewer(...)` without touching `@internal` `Decoder.feedback()`.
  - Expose `jitter: Getter<Duration | undefined>` on `Watch.Audio.DecoderOutput` backed by `#measured` (container ingress spread). Keep zero-overhead behavior (no extra timers when unobserved).
- **`@moq/publish` (`js/publish/src/broadcast.ts`)**:
  - Expose `renditions: Getter<ReadonlyMap<string, RenditionInfo>>` (or a read-only view exposing `readonly name: string`, `readonly kind: Kind`, `readonly config: Getter<unknown>`, and `readonly stats: Getter<Stats.RenditionInput | undefined>`, without writable `Signal` setters or `close()`) on `BroadcastOutput` derived from `#renditions`, allowing callers (and `@moq/room` `Local` consumers via `local.camera.broadcast.out.renditions` and `local.screen.broadcast.out.renditions`) to inspect registered renditions and read their stats without mutating or closing producer handles.
- **`@moq/room` (`js/room/src/local.ts`)**:
  - Accept optional `stats`, `probe`, `sample`, and `echoPath` inputs in `LocalProps` (mirroring `Publish.BroadcastInput`) and forward them to `cameraBroadcast` and `screenBroadcast`.
- Add unit tests for each new output/passthrough across `js/watch`, `js/publish`, and `js/room`, update `api/*.api.md` snapshots, and confirm `just api-diff --deny` accepts all additions as additive in `0.22.x`.
- Unblocks `moq-dev/hang.live`'s `quest/m2/network-xray.md` once published/bumped.

## Closes

- [#11492](https://github.com/moq-dev/moq/issues/11492)
