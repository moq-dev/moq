# [M] Guard insecure-context capture, surface @moq/publish audio errors, and clarify @moq/libav asset failures

## Goal

Eliminate unhandled `TypeError` crashes and stuck `"prompting"` capture states in insecure contexts (such as `http://<LAN-IP>` via `vite --host`), surface `@moq/publish` audio capture and encoder setup failures on `audio.out.error`, attach actionable asset-hosting guidance when `@moq/libav` fails to load in bundled apps, and align `support.isSupported()` Opus fallback reporting with `Browser.Libav.polyfill()`.

Non-goals: replacing `@moq/libav` (owned by [replace-libav-with-kodecs-wasm](/quest/0.24/replace-libav-with-kodecs-wasm.md)); or changing `opus.application` handling in `@kixelated/libavjs-webcodecs-polyfill` (owned by [opus-polyfill-application](/quest/0.22.0/opus-polyfill-application.md)).

## Plan

Verified state on `main` (`0a97e9936f`):

1. **Insecure-context `navigator.mediaDevices` crashes and stuck `"prompting"` state**:
   - `js/publish/src/source/device.ts:100,148,188`: unconditionally accesses `navigator.mediaDevices` (`effect.event(navigator.mediaDevices, "devicechange", ...)`, `enumerateDevices()`, `getUserMedia()`), throwing an uncaught `TypeError: Cannot read properties of undefined` in non-secure contexts (`http://192.168.x.x:5173`, non-HTTPS iframes/webviews).
   - `js/publish/src/source/camera.ts:126,138-159` and `js/publish/src/source/microphone.ts:93,105-125`: set `this.#state.set({ kind: "prompting" })` and then call `navigator.mediaDevices.getUserMedia(...)` **outside** the `try { ... } catch (error)` block. When `navigator.mediaDevices` is `undefined` (or `getUserMedia` throws synchronously), the spawned task rejects unhandled, `this.#retry.rejected(error)` is never called, and `out.state` stays permanently stuck at `{ kind: "prompting" }`.
   - `js/publish/src/source/screen.ts:82`: wraps `getDisplayMedia` in an async IIFE so it reaches `ended`, but surfaces raw `TypeError: Cannot read properties of undefined (reading 'getDisplayMedia')` instead of explaining the secure-context requirement.
2. **Silent `@moq/publish` audio encoder and capture setup failures**:
   - `js/publish/src/audio/encoder.ts:342,385,445-456,806-830`: errors during `Browser.Libav.polyfill(hosted.url)`, `probe()`, or config validation only increment private `#failures` and rethrow inside `effect.spawn`, leaving `audio.out.error` permanently `undefined` (unlike `Video.Encoder` at `js/publish/src/video/encoder.ts:206-214`, which derives `out.error` from `#fatal ?? #failures[0]?.error`, and `Watch` `Audio.Decoder` at `js/watch/src/audio/decoder.ts:191,482`).
   - `js/publish/src/audio/capture.ts:171,500-520`: when `CaptureWorklet` / `AudioWorklet.addModule` fails (e.g., strict CSP without `Publish.assets(...)` or broken asset path), `Capture` increments private `#failures` (`blocked === "failed"`) without exposing the error to `Audio.Encoder.out.error`.
3. **Cryptic `@moq/libav` bundler failures and inaccurate Opus fallback detection**:
   - `js/browser/src/libav.ts:44-53`: in Vite, Next.js, Webpack, esbuild, and Bun consumer apps, bundlers relocate `@moq/libav` away from its `.wasm.mjs` and `.wasm.wasm` files (confirmed in `test/worklet/matrix.ts:106` and `demo/web/vite.config.ts:35-38`). Without `Watch.assets(...)`/`Publish.assets(...)` (and Vite `optimizeDeps.exclude: ["@moq/libav"]`), fallback browsers hit a 404 or `CompileError: expected magic word 00 61 73 6d` with no actionable error message, and `doc/lib/js/{watch,publish}.md` frame `assets()` solely under "Strict CSP".
   - `js/watch/src/support/index.ts:117` and `js/publish/src/support/index.ts:95`: both report `opus: "partial"` whenever native `isConfigSupported("opus")` returns false, even when both `globalThis.AudioEncoder` and `globalThis.AudioDecoder` exist, contradicting `js/browser/src/libav.ts:28` (which returns `true` without loading libav when both globals exist) and `js/watch/src/support/index.ts:116` (which already guards AAC with `globalThis.AudioDecoder ? "none" : "partial"`).

Implementation steps:

1. **Guard `navigator.mediaDevices` across `@moq/publish` capture sources**:
   - Add a small shared helper (e.g. `mediaDevices(kind)` in `js/publish/src/source/`) that returns `navigator.mediaDevices` when present or throws a descriptive `Error` naming the secure-context requirement (`HTTPS` or `localhost`) when `globalThis.navigator?.mediaDevices` is unavailable.
   - Guard `js/publish/src/source/device.ts` (`constructor`, `#enumerate`, `requestPermission`) so absent `navigator.mediaDevices` becomes a clean no-op instead of an uncaught `TypeError` (preserving `#14318`'s post-race `effect.abort.aborted` guard).
   - Move `getUserMedia` inside the `try/catch` block in `js/publish/src/source/camera.ts` and `js/publish/src/source/microphone.ts` (handling cleanup only once a promise is created) so any missing `mediaDevices` or synchronous throw calls `this.#retry.rejected(error)` and transitions `out.state` to `{ kind: "ended", error }`.
   - Use the same secure-context guard in `js/publish/src/source/screen.ts` before `getDisplayMedia`.
2. **Surface audio setup and capture failures on `Audio.Encoder.out.error`**:
   - Mirror `Video.Encoder` (`js/publish/src/video/encoder.ts:206-214`) in `js/publish/src/audio/encoder.ts`: track a `#fatal` signal plus `#failures: Signal<{ error: Error }[]>` (for `#runConfig` / `#runCatalog` / `Browser.Libav.polyfill` / `probe` errors). Keep `encoder.failed` and internal encoder gates driven solely by `#fatal` and config `#failures` so a failed replacement capture graph never interrupts a still-live track.
   - Track capture graph-load failure on an internal error signal in `js/publish/src/audio/capture.ts` (populated in `#guard` and `#graph`'s `addModule` catch), and surface it on `Audio.Encoder.out.error` only when no capture graph is currently delivering (`capture.out.format === undefined` and `out.catalog === undefined`, preserving the live-fallback behavior in `js/publish/src/audio/capture.ts:273-300` and `js/publish/src/ui/components/status-badge.ts:103`).
3. **Actionable `@moq/libav` bundler error and accurate `support.isSupported()`**:
   - In `js/browser/src/libav.ts:44-53`, catch `libav.load(...)` errors and rethrow an `Error` with `{ cause: err }` that tells the caller, when `base === undefined`, to host `node_modules/@moq/{watch,publish}/assets/*` and call `Watch.assets(...)` / `Publish.assets(...)` (and exclude `@moq/libav` from Vite `optimizeDeps`), or when `base` is set, names the configured `base.href` that failed to serve the worker/wasm files.
   - Update `doc/lib/js/watch.md:206-216` and `doc/lib/js/publish.md:164-172` to explain that `assets()` is needed both for strict CSP and for bundled apps supporting browsers that need the `@moq/libav` audio fallback.
   - Update `js/watch/src/support/index.ts:117` and `js/publish/src/support/index.ts:95` so Opus reports `"none"` instead of `"partial"` when `globalThis.AudioEncoder && globalThis.AudioDecoder` are both present (matching `js/browser/src/libav.ts:28` and the existing AAC check at `js/watch/src/support/index.ts:116`).
4. **Verify**:
   - Add deterministic unit tests for: (a) `Device`, `Camera`, `Microphone`, and `Screen` with `navigator.mediaDevices === undefined`, asserting zero uncaught throws and clean `{ kind: "ended", error }` states mentioning secure context; (b) `Audio.Encoder.out.error` surfacing `Browser.Libav.polyfill` failure, invalid config failure, and initial `Audio.Capture` worklet load failure, plus a regression test verifying a failed replacement capture graph while an active graph is live keeps the track running, `status-badge` `LIVE`, and `audio.out.error === undefined`; (c) `Browser.Libav.polyfill` actionable error messages with and without `base`; and (d) `support.isSupported()` Opus reporting when both WebCodecs globals exist but native Opus is unsupported.
   - Run `just check`.

Public API: none. Wire: none.

## Related

- [Fix SSR, HMR, and strict-CSP crashes in @moq/browser, @moq/watch, and @moq/publish](/quest/0.22.0/js-ssr-hmr-csp-safety.md) - companion browser consumer-DX fixes
- [Honor opus.application in libavjs-webcodecs-polyfill](/quest/0.22.0/opus-polyfill-application.md) - upstream polyfill fix
- [Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.24/replace-libav-with-kodecs-wasm.md) - replaces `@moq/libav` in `0.24`
