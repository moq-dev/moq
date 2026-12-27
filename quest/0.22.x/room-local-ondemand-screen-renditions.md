# [S] Expose onDemand and configurable screen capture and renditions on @moq/room Local

## Goal

Extend `@moq/room`'s `Local` (`js/room/src/local.ts`) additively in `0.22.x` so callers can configure `onDemand` encoding (`"off" | "retain" | "all"`) on `Local` broadcasts and configure screen-share capture constraints and video renditions (for example, a 3-intent on-demand ladder of 4K crisp text, 1080p60 smooth motion, and 540p SD), while keeping the existing defaults (`onDemand: "retain"`, 1080p30 capture cap, and `video/hd` 1080p + `video/sd` 540p) unchanged and covering every configured screen encoder in `local.screen.error` and `local.screen.retry()`.

Non-goals: ABR rendition chaining (`lower` rungs) on `@moq/room` `Local` (tracked in [Chain browser video renditions for ABR step-down and recovery](/quest/0.23/publish-abr-rendition-chaining.md)), configurable camera renditions, or breaking changes to `LocalInput` / `Local.Screen` under `phase = "additive"`.

## Plan

Decided 2026-12-26 (maintainer, `/quest-import` on [#14343](https://github.com/moq-dev/moq/issues/14343)):

- ✅ Plan in `quest/0.22.x/` as an additive `LocalProps` extension on `@moq/room` `Local` exposing `onDemand` broadcast control and configurable screen-share capture constraints and video renditions, while preserving existing 1080p30 HD/SD defaults and covering all configured screen encoders in `recovery(...)` (rejected: bypassing `@moq/room` `Local` in downstream apps, or deferring to `0.23`).

### 1. Additive API shape (`js/room/src/local.ts`)

Mirror existing `LocalInput` shared broadcast inputs (`stats`, `probe`, `sample`, `echoPath`) and `LocalProps["screen"]["audio"]` nesting so this is the target long-term API directly, with no config-bag antipatterns or deprecated shims:

- **`LocalInput`** (`js/room/src/local.ts:24-45`):
  - Add optional `onDemand?: Getter<Publish.OnDemand>;` (kept optional on `LocalInput` during `phase = "additive"`, matching `stats?`, defaulted in the constructor via `getter(props.onDemand ?? "retain")` and wired to both `cameraBroadcast` and `screenBroadcast`).
- **`LocalProps["camera"]`** and **`LocalProps["screen"]`** (`js/room/src/local.ts:57-78`):
  - Add optional `onDemand?: GetterInit<Publish.OnDemand>;` to both `camera` and `screen` so a caller can override the top-level `onDemand` per broadcast (for example, keeping camera warm on `"retain"` while running a multi-rung screen ladder on `"all"`). When omitted, each broadcast inherits `this.in.onDemand`.
  - Add nested `video` under `LocalProps["screen"]`, mirroring `screen.audio`:
    ```ts
    video?: {
        /**
         * Video constraints passed to `Publish.Source.Screen` (`getDisplayMedia`).
         * Defaults to `{ frameRate: { ideal: 30 }, width: { max: 1920 }, height: { max: 1080 } }`.
         */
        constraints?: Publish.Video.Constraints | Signal<Publish.Video.Constraints | boolean | undefined>;
        /**
         * Video renditions published on `{identity}/screen.hang`, keyed by catalog track name
         * (e.g. `"video/uhd"`, `"video/hd"`, `"video/sd"`).
         * Defaults to `{ "video/hd": { maxPixels: 1920 * 1080 }, "video/sd": { maxPixels: 960 * 540 } }`.
         */
        renditions?: Readonly<Record<string, Publish.Video.Config | Signal<Publish.Video.Config | undefined>>>;
    };
    ```
  - Accepting `Publish.Video.Constraints | Signal<Publish.Video.Constraints | boolean | undefined>` matches `Publish.Source.ScreenProps["video"]` directly without `Signal` invariance issues while letting callers pass a plain constraints object. Keying `renditions` by track name guarantees unique track names by construction and matches `Publish.Video.EncoderProps["config"]` (`Config | Signal<Config | undefined>`).

### 2. Validation, wiring, and recovery (`js/room/src/local.ts`)

- **Upfront validation** (before constructing `#signals` or any `Publish.Source.*`, matching `knob(...)` at `js/room/src/local.ts:135-145`):
  - If `props.screen?.video?.renditions !== undefined`, read `Object.entries(renditions)` once and refuse an empty map (`RangeError`) or any empty/reserved track name (`""`, `"audio"`, or `Publish.Broadcast.CATALOG_TRACK`) with `TypeError`/`RangeError`, so an invalid config throws before opening any capture source or broadcast.
- **Screen source and broadcasts** (`js/room/src/local.ts:181-195`, `:224-251`):
  - Pass `video: props.screen?.video?.constraints ?? DEFAULT_SCREEN_CONSTRAINTS` to `new Publish.Source.Screen(...)`, where `DEFAULT_SCREEN_CONSTRAINTS` holds the existing `{ frameRate: { ideal: 30 }, width: { max: 1920 }, height: { max: 1080 } }`.
  - Pass `onDemand: props.camera?.onDemand !== undefined ? getter(props.camera.onDemand) : this.in.onDemand` to `cameraBroadcast`, and symmetrically `props.screen?.onDemand` to `screenBroadcast`.
- **Screen encoders and generalized `recovery(...)`** (`js/room/src/local.ts:294-310`, `:363-372`):
  - Replace hardcoded `screenHd` / `screenSd` construction with a loop over the resolved rendition entries (defaulting to `[["video/hd", { maxPixels: 1920 * 1080 }], ["video/sd", { maxPixels: 960 * 540 }]]`), creating one `new Publish.Video.Encoder(name, { broadcast: screenBroadcast, capture: screenCapture, enabled: this.#screenPublished, bandwidth, config })` per entry and registering `this.#signals.cleanup(() => encoder.close())`.
  - Generalize `recovery(encoders: readonly Publish.Video.Encoder[])` to derive `error` from `encoders.map((encoder) => encoder.out.error)` (`(...errors) => errors.find((error) => error !== undefined)`) and call `encoder.retry()` on every encoder in `encoders`. Use `recovery([cameraHd, cameraSd])` and `recovery(screenEncoders)`.
  - Update the JSDoc on `Local.Screen.capture` (`js/room/src/local.ts:435`) from "feeding the hd and sd renditions" to "feeding the screen renditions", and document `onDemand` and custom screen renditions in `doc/lib/js/room.md` / `js/room/README.md`.

### 3. Verification

- Extend `js/room/src/local.test.ts` (capturing source constructor args in `FakeSource` and rendition names/configs in `FakePipeline`):
  - Defaults unchanged: `onDemand` resolves to `"retain"` on both broadcasts, `Publish.Source.Screen` receives 1080p30 constraints, and screen encoders are `"video/hd"` (`1920 * 1080`) and `"video/sd"` (`960 * 540`).
  - Top-level `onDemand` (plain value and reactive `Signal`) reaches both `cameraBroadcast` and `screenBroadcast`; `screen.onDemand` and `camera.onDemand` override top-level `onDemand` independently.
  - Custom `screen.video.constraints` reaches `Publish.Source.Screen`.
  - Custom 3-rung `screen.video.renditions` (e.g. `video/uhd`, `video/hd`, `video/sd` with custom `maxPixels` and `frameRate`) constructs all three encoders on `screenBroadcast`, gates all of them on `#screenPublished`, and covers all three in `local.screen.error` (first error wins, clearing surfaces the next) and `local.screen.retry()`.
  - Invalid `screen.video.renditions` (empty `{}` or reserved names `""`, `"audio"`, `"catalog.json"`) throws before constructing any source or broadcast.
- Run `just js fast room`, `just js check`, and `just api-diff --deny --changed=origin/main` (via `just ci`) to verify strict additive compatibility.

Public API: additive optional `onDemand` on `LocalInput`, `LocalProps["camera"]`, and `LocalProps["screen"]`, and optional `video: { constraints?, renditions? }` on `LocalProps["screen"]` in `@moq/room`. Wire: none.

## Closes

- [#14343](https://github.com/moq-dev/moq/issues/14343)

## Related

- [Chain browser video renditions for ABR step-down and recovery](/quest/0.23/publish-abr-rendition-chaining.md) - chains `Local`'s configured screen renditions in `0.23`
