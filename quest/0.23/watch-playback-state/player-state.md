# [M] Expose combined player state and drive watch UI solely from it

## Goal

Expose one combined, plain serializable `player.out.state` signal on `Player` (and mirror it on `<moq-watch>`'s `out.state`) and drive the built-in `<moq-watch-ui>` solely from it: fixing the `LIVE` badge while paused or rewound, reporting a failed catalog as failed rather than offline, surfacing audio decoder and renderer failures alongside connection/broadcast/source/video errors, and keeping the connection and video failure notices with their Retry buttons that landed for `#12920`/`#12922`.

Non-goals: `player.out.quality` telemetry (next quest), `player.echo`, failed-join events, or removing existing `0.22` signals.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12923](https://github.com/moq-dev/moq/issues/12923) and [moq-dev/moq#12926](https://github.com/moq-dev/moq/issues/12926)):
- ✅ Split combined playback state (`player.out.state`) as child 2 after `audio.out.blocked` and before `player.out.quality` (rejected: all-at-once; combined state alone without quality).
- ✅ Fold the `#12926` "`LIVE` badge while paused/rewound" bullet here (`## Related` to `#12926`; the resize+docs quest in another PR owns `## Closes` for `#12926`).
- ✅ Report a failed catalog as failed (`"error"` with `broadcast.out.error` set) rather than offline, and design `player.out.state` as plain serializable data (no `Error` instances or DOM nodes) ready for `/quest/m4/plan-watch-worker.md`, able to absorb retry/error display from `#12920`/`#12922`.
- ✅ Model `PlayerState` as a discriminated union whose variants carry their own data (per `AGENTS.md`), rejected: a flat bag of independent booleans/strings (permits impossible states like `offline && buffering`) or keeping orthogonal UI flags (`audioBlocked`, `live`, `videoHidden`) on separate side-signals (violates driving the built-in UI solely from `player.out.state`).
- ✅ Add an optional `connection` input on `PlayerInput` (a narrow structural `Getter` slice of `Moq.Connection` covering `url`, `status`, `error`, `failure`, `probe`, `sample`, and `transport`, wired from `<moq-watch>`'s `out.connection`): keeps `0.22` additive, gives headless `Player` callers full connection/retry state and transport quality, and degrades cleanly to origin/broadcast/media state when omitted (rejected: keeping `Player` connection-free and overlaying in `<moq-watch>` only).

Verified state on `main` (`792f1317d2`):
- `js/watch/src/ui/indicators.ts:22-32` returns `{ variant: "live", text: "Live" }` whenever `broadcast === "live"` and video has not failed, ignoring `paused` and `mode === "dvr"` (rewound/historical playhead).
- `js/watch/src/ui/indicators.ts:83-115` (`observeIndicators`, not exported in `js/watch/api/*.api.md`) combines `connection.{url,status,error}`, `broadcast.out.{status,error}`, `source.out.error`, `video.out.error` (through `videoError()` in `components/primary.ts:12-14`, which ignores a withdrawn or muted source), `controls.{paused,delay}`, and `stalled`, but misses `audio.out.error` and `renderer.out.error`. Meanwhile `center-play.ts:15-22` and `hidden-indicator.ts:7-26` duplicate separate signal reads (`document.hidden`, `renderer.out.visible`, `controls.paused`, `broadcast.out.*`, `source.out.error`).
- `#12920` ([moq-dev/moq#13060](https://github.com/moq-dev/moq/pull/13060)) and `#12922` ([moq-dev/moq#13063](https://github.com/moq-dev/moq/pull/13063)) have landed: `video.out.error` is set only once a decoder restart and every fallback rendition failed, `failed-indicator.ts` shows it with a Retry button calling `video.retry()`, and `refused-indicator.ts` shows a connection that gave up (`connection.error`) with a Retry button calling `connection.retry()`. All center notices share `notice.ts`.
- `js/watch/src/broadcast.ts:917-921` catches non-`UnsupportedVersion` catalog failures in `#readCatalog`, only logs `console.error(...)`, and leaves `status = "absent"`, which `#runStatus` (`:578-606`) turns into `"offline"` with `out.error === undefined`. Manual catalog rejection (`:814-836`, tested at `js/watch/src/broadcast.test.ts:308-310`) similarly logs and stays on `"loading"`.
- `js/watch/src/player.ts:17-125` takes `origin` and `viewer.viewers` but not `connection`; `<moq-watch>` (`js/watch/src/element.ts:185-187`) holds `out.connection: Getter<Moq.Connection>`, which already exposes `url`, `status`, `error`, and `failure` (`js/net/src/connection/pool.ts:178-195`).

Implementation guidance:
- **Fix failed catalogs in `Broadcast` (`js/watch/src/broadcast.ts`)**:
  - Track catalog parse/validation/unexpected fetch errors in `#catalogError` alongside `#requestError`, scoped to the catalog run and cleared in `effect.cleanup(...)` (just as `#raw`, `#progress`, and `#requestError` are today) so a publisher leaving or setting `enabled = false` clears `#catalogError` and returns `broadcast.out.status` to `"offline"`.
  - Keep `Catalog.UnsupportedVersion` as `status = "unsupported"`, keep `Json.Snapshot.Consumer.#apply` (`js/json/src/snapshot/consumer.ts:213-226`) swallowing recoverable frame-level JSON corruption to resync from the next snapshot (`#10568`), and keep clean stream endings / route withdrawals (`NetError.Stream`, `NetError.Dropped`, or aborted runs) as `"absent"`/`"offline"`. For rejected fetched or manual catalogs reaching `Broadcast` (schema/version errors from `decoder.decode()`, `Catalog.checkRenditions`, `Catalog.checkResolvable`, MSF parse errors, or unexpected fetch errors), set `broadcast.out.status` to `"error"` and expose the `Error` on `broadcast.out.error`.
  - Update `js/watch/src/broadcast.test.ts:308-310` and add fetched-catalog failure coverage verifying `status === "error"`, `out.error` is populated, and publisher withdrawal or `enabled = false` clears the error back to `"offline"`.
- **Expose `videoHidden` cause on `Video.Renderer` (`js/watch/src/video/renderer.ts`)**:
  - Today `renderer.out.visible` collapses tab-hidden vs off-screen intersection into one boolean, forcing `hidden-indicator.ts` to attach its own `visibilitychange` listener. Track the plain serializable gate reason internally (or on `Renderer`: `"tab" | "offscreen" | undefined`, omitting `"never"` since that is an explicit caller choice) so `Player` can include it in `player.out.state` without DOM listeners in the UI.
- **Define serializable `PlayerState` and `player.out.state` (`js/watch/src/player.ts`, `js/watch/src/element.ts`)**:
  - Add an optional `connection` input on `PlayerInput` accepting a narrow structural `Getter` slice of `Moq.Connection` (`url`, `status`, `error`, `failure`, `probe`, `sample`, `transport`) and wire `<moq-watch>`'s `out.connection` into it. When `connection` is omitted by headless `Player` callers, degrade cleanly to origin/broadcast/media state.
  - Export `PlayerState` as a plain JSON- and `postMessage`-serializable discriminated union keyed by `kind`:
    - `{ kind: "idle"; reason: "disabled" | "no-url"; paused: boolean }`
    - `{ kind: "connecting"; paused: boolean; retry?: { message: string } }` (uses `connection.failure?.message` while the connection is still retrying; one that gave up is `failed` with `source: "connection"`)
    - `{ kind: "offline"; paused: boolean }`
    - `{ kind: "loading"; paused: boolean }`
    - `{ kind: "paused"; live: boolean; secondaryError?: { source: "video" | "audio"; kind: "unsupported" | "failed"; codecs?: string[]; message: string } }` (broadcast is ready and playback is paused; `live` is `mode === "live"`, false when rewound in `"dvr"`)
    - `{ kind: "buffering"; live: boolean; audioBlocked: boolean; videoHidden?: "tab" | "offscreen"; secondaryError?: { source: "video" | "audio"; kind: "unsupported" | "failed"; codecs?: string[]; message: string } }`
    - `{ kind: "playing"; live: boolean; audioBlocked: boolean; videoHidden?: "tab" | "offscreen"; secondaryError?: { source: "video" | "audio"; kind: "unsupported" | "failed"; codecs?: string[]; message: string } }`
    - `{ kind: "unsupported"; paused: boolean; reason: "catalog" | "video" | "audio"; codecs?: string[]; message: string }`
    - `{ kind: "failed"; paused: boolean; source: "connection" | "broadcast" | "catalog" | "video" | "audio" | "renderer"; message: string; retrying?: boolean }`
  - Carrying `paused: boolean` on `idle`, `connecting`, `offline`, `loading`, `unsupported`, and `failed` preserves shipped UI behavior whenever a player mounts paused (including before `url` is set) or enters a non-playing/error state while paused (center play button stays shown, buffering spinner stays hidden while paused, chrome stays pinned, and the status indicator still displays) without `<moq-watch-ui>` reading `controls.paused` directly.
  - Precedence order: `idle` (disabled / no URL) -> `unsupported` / `failed` from the connection, then the broadcast/catalog -> `connecting` -> `offline` -> `unsupported` / `failed` from the primary media source/decoder (per `primary()` in `js/watch/src/ui/components/primary.ts`) or renderer -> `loading` -> `paused` -> `buffering` -> `playing`. Media and renderer errors rank below `offline` because they can outlive the broadcast, and the shipped UI shows media errors only while it is `loading` or `live` (`js/watch/src/ui/indicators.ts:36-55`). Only primary media (video when video renditions exist, else audio) or the renderer produces top-level `unsupported`/`failed`; a non-primary media failure (such as an audio decoder error or unsupported audio codec while video plays) is carried in `secondaryError` on `paused`/`buffering`/`playing` so playing video is never hidden behind an audio error. Blocked autoplay (`audio.out.blocked`) never promotes `"playing"` into `"buffering"`.
  - Add required `blocked: Getter<boolean>` on `Audio.DecoderOutput` (promoting the internal signal from [audio-blocked](/quest/0.22.0/audio-blocked.md)) and required `state: Getter<PlayerState>` on `PlayerOutput` and `<moq-watch>`'s `out` directly in `0.23` (no optional `?` additive shims).
- **Drive `<moq-watch-ui>` solely from `player.out.state` (`js/watch/src/ui/`)**:
  - Replace `observeIndicators` and direct status/error/paused/visibility reads across `js/watch/src/ui/element.ts` and `components/{live-badge,buffering-indicator,center-play,offline-indicator,refused-indicator,unsupported-indicator,failed-indicator,hidden-indicator}.ts` (plus the `"Tap for sound"` component from child 1) with pure rendering of `watch.out.state`.
  - Keep the Retry buttons as actions chosen by `state`: `failed` with `source: "connection"` calls `retry()` on the current `watch.out.connection`, and with `source: "video"` calls `watch.video.retry()`. Keep the shipped viewer text ("Could not connect", "Could not play this video") rather than showing the raw `message`.
  - Keep `videoError()`'s rule that a withdrawn or muted video source is not a failure when deriving `failed` with `source: "video"`.
  - Fix the LIVE badge (`live-badge.ts`): show the pulsing red `LIVE` badge only when `state.kind === "playing" || state.kind === "buffering"` and `state.live === true`; show a non-pulsing `PAUSED` badge when `state.kind === "paused"`, and a non-pulsing `DVR` badge when `live === false` (rewound), keeping the badge clickable to open the Latency tab.
  - Update internal test/interop callers of `observeIndicators` (`js/watch/src/ui/indicators.test.ts`, `js/watch/src/ui/components/unsupported-indicator.test.ts`, `js/watch/src/element.test.ts`, `js/watch/src/flow.test.ts`, `js/watch/src/offline.test.ts`, `js/watch/src/playback.test.ts`, `test/interop/clients/js/buffering/main.ts`, `test/interop/clients/js/audio-unsupported/main.ts`).
- **Verification**:
  - Deterministic unit tests in `js/watch/src/player.test.ts` and `js/watch/src/ui/` covering every `PlayerState` variant, precedence (connection vs broadcast vs catalog vs decoder vs renderer errors, and `offline` over a stale codec or renderer error), `JSON.stringify` / `structuredClone` round-trip, paused/DVR badge transitions (never `LIVE` while paused or rewound), failed catalog reporting `"failed"`/`"error"`, and blocked autoplay staying `"playing"` with `audioBlocked: true`.
  - Browser checks in `test/interop/clients/js/harness.browser.ts` (`buffering`, `audio-unsupported`, `ui-dom`) and `decoder-recovery.browser.ts` (Retry after a real decoder failure) pass with the UI driven solely from `out.state`.
  - Update `js/watch/api/index.api.md` and `js/watch/api/element.api.md` via `just js fix` and verify `just api-diff --deny js` passes.

Public API: breaking (`Audio.DecoderOutput.blocked: Getter<boolean>`, `PlayerOutput.state: Getter<PlayerState>`, `<moq-watch>` `out.state: Getter<PlayerState>`, `PlayerState` type, and optional `PlayerInput.connection` in `@moq/watch` / `@moq/watch/element`). Wire: none.

## Required

- [Report autoplay-blocked audio as audio.out.blocked](/quest/0.22.0/audio-blocked.md) - provides `audio.out.blocked` so `player.out.state` distinguishes blocked autoplay from buffering

## Related

- [#12926](https://github.com/moq-dev/moq/issues/12926) - owns the `LIVE` badge while paused or rewound bullet; resize and docs stay with the quest closing `#12926`
- [Plan: where the watch worker lives and who spawns it](/quest/m4/plan-watch-worker.md) - `player.out.state` stays plain serializable data so it can cross a worker signal bridge
