# [L] Redesign @moq/watch, @moq/publish, and @moq/room app APIs (Connection/source, writable Signals, symmetric controls, unified errors)

## Goal

Ship one cohesive `0.23.0` app-layer API across `@moq/watch`, `@moq/publish`, and `@moq/room` by consolidating the overlapping `0.22.x` shims and redesigns into one clean, symmetric surface:

1. **Direct `Connection` or discriminated source (`@moq/watch`, `@moq/publish`, `@moq/room`)**: `Player`, `Broadcast`, and `Local` accept a `Connection` directly (auto-wiring `origin`, `bandwidth`/`viewers`, `probe`, `sample`, and `transport` so apps cannot silently drop `probe`/`sample`) or an explicit standalone source (`Origin` / direct `Broadcast.Consumer` via a discriminated source union on `Player`, replacing conflicting `origin`/`follow` knobs).
2. **Direct writable `Signal` controls**: replace the split between `readonly in.*` getters and caller-allocated wrapper `Signal`s + bridging `Effect`s with direct writable `Signal` controls initialized from optional constructor props (accepting plain values or shared `Signal`s, matching `Local.enabled`).
3. **Symmetric `@moq/room` `Local` / `Member` controls & pan**: replace flat `Local` / `Member` flag bags (`cameraEnabled`/`cameraName`/`cameraVisible`, etc.) with nested symmetric `camera` / `microphone` / `screen` / `audio` controllers (making `Member.canvas` consistent, exposing `viewer.viewers` cleanly, and aligning `@moq/watch` `Audio.Emitter` stereo `pan` cleanly).
4. **Unified `@moq/publish` `out.error` & required telemetry/DVR fields**: expose one reactive `out.error` on `@moq/publish` (`Broadcast`, `Source.Camera`, `Source.Microphone`, `Source.Screen`, `Source.File`, `<moq-publish>`) instead of scattered error fields/callbacks, make all `0.22.x` optional telemetry and DVR shims required (`Audio.DecoderOutput.jitter`, `BroadcastOutput.renditions`, `BroadcastInput.{transport,thumbnail}`, `LocalInput.{stats,probe,sample,transport}`, `Local.Camera.{error,retry}`, `PlayerInput.{mode,archive}`, `PlayerOutput.broadcast`, `<moq-watch>` `out.broadcast`, `SyncInput.mode`), add `"mode"` and `"archive"` to `<moq-watch>`'s `observedAttributes`, expose `controls.mode`, and delete `<moq-watch>`'s `MutationObserver` workaround.

Note: `latestFrame` is intentionally left untouched (`js/browser/src/video/latest.ts` already closes held `VideoFrame`s on replacement/end/teardown, and `js/watch/src/video/decoder.ts` intentionally preserves the paused/switching picture). Splitting `@moq/watch`'s bundle into extra entrypoints is deferred until `@moq/net` itself shrinks (avoiding entrypoint churn before bundle savings materialize).

Non-goals: rewriting lower-level protocol packages (`js/{net,qmux,hang,json,msf,auth,stats}`), duplicating [watch-playback-speed](/quest/0.23/watch-playback-speed.md) (`speed` attribute/control) or [watch-playback-state](/quest/0.23/watch-playback-state/README.md) (`player.out.state` / `player.out.quality`, which build on this quest), or shipping a multi-entrypoint `@moq/watch` bundle split.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ graduate `js-connection-controls-spike` from a throwaway spike into a settled `0.23.0` implementation quest and consolidate `watch-direct-source-union`, `js-room-symmetric-controls`, `js-telemetry-fields-required` (`#12303`), `@moq/publish` unified `out.error` (from `js-watch-bundle-and-publish-errors`, deferring the `@moq/watch` bundle split until `@moq/net` shrinks), and the `@moq/watch`/`@moq/publish`/`@moq/room` `0.22.x` optional shims into this single coordinated app-layer redesign (rejected: running five separate overlapping breaking PRs across `js/{watch,publish,room}`; splitting `@moq/watch` entrypoints prematurely).

Steps:

1. **Direct `Connection` + discriminated source union (`js/watch`, `js/publish`, `js/room`)**:
   - Accept either `Connection` (auto-wiring `origin`, `bandwidth`/`viewers`, `probe`, `sample`, `transport`) or an explicit standalone `Origin` on `Player`, `Broadcast`, and `Local`.
   - On `@moq/watch` `Player`, replace ambiguous optional `origin` + `broadcast` / direct-mode props with a discriminated source union (e.g., `{ kind: "connection", connection, name }` / `{ kind: "origin", origin, name }` / `{ kind: "broadcast", broadcast }`, or clean union over `Connection | Origin.Reader | Broadcast.Consumer`) so direct-broadcast playback and origin-routed playback cannot collide or omit required fields.
   - Clean up `viewer.viewers` naming on `Player` and delete redundant manual `{ origin, bandwidth, probe, sample, transport }` prop threading from `Local` -> `Broadcast`.
2. **Direct writable `Signal` controls (`js/watch`, `js/publish`, `js/room`)**:
   - Replace split `readonly in.*` getters + caller wrapper `Signal`/`Effect` boilerplate with direct writable `Signal` controls on `Player`, `Broadcast`, and `Local` (initialized from optional constructor props accepting a plain value or a shared `Signal`, with clean ownership/disposal so passing a shared `Signal` never double-disposes).
3. **Symmetric `@moq/room` `Local` / `Member` controls (`js/room`, `js/watch`)**:
   - Unify `Local` and `Member` onto symmetric nested device/media control objects (`camera`, `microphone`, `screen`, `audio`, consistent `Member.canvas`), removing flat ad-hoc prop bags and aligning `@moq/watch` `Audio.Emitter` stereo `pan`.
4. **Unified `@moq/publish` `out.error` and `0.22.x` required-field sweep**:
   - Standardize error reporting across `@moq/publish` sources, `Broadcast`, and `<moq-publish>` onto reactive `out.error` (fixing swallowed/split startup and device errors).
   - Remove `0.22.x` optional `?` shims across app packages:
     - `@moq/watch`: `Audio.DecoderOutput.jitter`, `PlayerInput.{mode,archive}`, `PlayerOutput.broadcast`, `<moq-watch>` `out.broadcast`, `SyncInput.mode`; add `"mode"` and `"archive"` to `<moq-watch>`'s `observedAttributes`, expose `controls.mode`, and delete `<moq-watch>`'s `MutationObserver` workaround from `#12103`.
     - `@moq/publish`: `BroadcastOutput.renditions`, `BroadcastInput.{transport,thumbnail}`.
     - `@moq/room`: `LocalInput.{stats,probe,sample,transport}`, `Local.Camera.{error,retry}` (folded into symmetric `camera` controller).
5. **Update tests, demos, docs, and API snapshots**:
   - Migrate all workspace callers (`js/watch`, `js/publish`, `js/room`, `js/demo`, `test/interop/clients/js/`).
   - Regenerate `js/{watch,publish,room}/api/*.api.md` via `just js fix`, mark the PR title with `!`, and document every breaking change under `## Impact` for `MIGRATE.md`.
   - Run `just check`, `just js smoke`, and browser interop tests (`just test interop --all`).

Public API: breaking across `@moq/watch`, `@moq/publish`, and `@moq/room` (direct `Connection`/source union, writable `Signal` controls, symmetric `Local`/`Member` controls, unified `@moq/publish` `out.error`, required `0.22.x` telemetry and DVR fields, `<moq-watch>` `observedAttributes` without `MutationObserver`). Wire: none.

## Closes

- [#12303](https://github.com/moq-dev/moq/issues/12303)

## Related

- [Expose combined player state and drive watch UI solely from it](/quest/0.23/watch-playback-state/player-state.md) - builds `player.out.state` on top of this unified `Connection`/source and writable `Signal` shape
- [Variable playback speed for DVR in @moq/watch](/quest/0.23/watch-playback-speed.md) - adds `speed` cleanly onto this `0.23` `@moq/watch` API
- [Clean up 0.22.x JS additive shims in @moq/net and @moq/hang](/quest/0.23/js-022-additive-shims.md) - companion `0.22.x` shim sweep for lower-level `@moq/net` and `@moq/hang`
