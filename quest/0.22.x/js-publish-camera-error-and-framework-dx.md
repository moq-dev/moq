# [S] Expose MoqPublish.cameraError, ship framework JSX types, and document bundler asset setup

## Goal

Reconcile the documented-but-`@internal` `MoqPublish.cameraError` property, fix the React authentication race in `doc/lib/js/frameworks.md`, ship complete TypeScript JSX intrinsic element declarations for `<moq-watch>`, `<moq-watch-ui>`, `<moq-publish>`, `<moq-publish-ui>`, and support elements, and document zero-Nix Vite/Next.js/Bun bundler setup (including `@moq/libav` `optimizeDeps` exclusion and `assets()`).

Non-goals: fixing SSR/HMR/CSP runtime crashes (owned by [js-ssr-hmr-csp-safety](/quest/0.22.0/js-ssr-hmr-csp-safety.md)); adding direct `Connection` props or writable `Signal` controls to `Player`/`Broadcast`/`Local` (owned by [js-connection-controls-spike](/quest/0.23/js-connection-controls-spike.md)); or rewriting `?jwt=` auth snippets in `doc/lib/js/{room,watch,publish}.md` (owned by [docs-and-api-examples](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md)).

## Plan

Verified state on `main` (`0a97e9936f`):

1. **Documented property stripped from `.d.ts`**:
   - `doc/lib/js/publish.md:40` instructs consumers: *"If the camera fails to start, the element clears `source` and sets `cameraError`, so set `source` to `"camera"` again."*
   - `js/publish/src/element.ts:219` marks `readonly cameraError = new Signal<Error | undefined>(undefined)` as `/** @internal ... */`, so `stripInternal: true` (`js/tsconfig.json:11`) strips it from `dist/element.d.ts` and `js/publish/api/element.api.md`. Any TypeScript caller following the doc gets a compile error (`Property 'cameraError' does not exist on type 'MoqPublish'`).
2. **Broken React auth pattern and incomplete JSX declarations in `doc/lib/js/frameworks.md`**:
   - `doc/lib/js/frameworks.md:40-67` renders `<moq-watch ref={ref} url={url} ...>` while showing `// el.connection = sharedConnection;` inside `useEffect`. Passing `url` in JSX while attaching `el.connection` asynchronously in `useEffect` triggers an immediate unauthenticated dial to `url` on mount before `useEffect` executes.
   - `doc/lib/js/frameworks.md:72-93`'s manual `IntrinsicElements` snippet omits documented attributes on `<moq-watch>` (`captions`, `visible`, `backend`, `follow`, `mode`, `archive`, `volume`, `catalog-format`, `video-priority`, `audio-priority`, `versions`) and `<moq-publish>` (`idle`, `preview`, `backend`, `visible`, `announce`, `stats`, `versions`), and omits `<moq-watch-ui>`, `<moq-publish-ui>`, `<moq-watch-support>`, and `<moq-publish-support>`.
   - Importantly, React 19 has two distinct code paths for custom elements: before registration (on the first SSR/client mount while `@moq/watch/element` is still loading via `useEffect`), React falls back to `setAttribute(name, '' + value)`; after registration, React assigns directly to any matching JS property setter (`js/watch/src/element.ts:621,679,766,790,808`). That means:
     - `Duration`-typed props (`lookahead`, `stretch`, and non-keyword `delay` values) fail in JSX in **both** directions: strings like `"300ms"` throw on post-registration property setters, while `Duration` instances throw `TypeError: a Duration is not a number` on pre-registration `'' + value` coercion (`js/clock/src/types.ts:247-250`). Keep `delay?: "auto" | "instant"` in JSX, omit `lookahead` and `stretch` from JSX types, and keep `doc/lib/js/frameworks.md:72`'s guidance to set `Duration` properties on the ref after `customElements.whenDefined`.
     - Hyphenated HTML attributes (`video-priority`, `audio-priority`, `catalog-format`, `echo-path`) always go through `setAttribute` both before and after registration, whereas camelCase property names (`videoPriority`, `audioPriority`) would be silently lost as unobserved attributes before registration; type only the hyphenated names in JSX.
3. **Undocumented zero-Nix bundler requirements**:
   - `demo/web/vite.config.ts:35-38` requires `optimizeDeps: { exclude: ["@moq/libav"] }`, and `test/worklet/matrix.ts:106` notes that consumer bundlers move `@moq/libav` away from its worker and `.wasm` files so bundled apps must copy `node_modules/@moq/{watch,publish}/assets/*` and call `Watch.assets(...)` / `Publish.assets(...)` for fallback browsers. None of this appears in `doc/lib/js/frameworks.md`.

Implementation steps (once `## Waiting` settles):

1. **Reconcile `MoqPublish.cameraError`**:
   - Under the recommended option: expose `cameraError` publicly on `MoqPublish` (`js/publish/src/element.ts:219`) as a read-only `Getter<Error | undefined>` (wrapping a private `#cameraError = new Signal<Error | undefined>(undefined)` so external callers cannot overwrite it, keeping `<moq-publish-ui>` reading it cleanly) and update `js/publish/api/element.api.md` via `just js fix`.
   - Under the alternative: keep `cameraError` `@internal`, update `onCameraError` (`js/publish/src/element.ts:361-366`) so a failed camera leaves its `Source.Camera` (with `{ kind: "ended", error }`) readable instead of clearing `this.source = undefined` (which currently destroys `el.sources.video`), and update `doc/lib/js/publish.md:40` to read `el.sources.video.peek()?.out.state`.
2. **Ship complete JSX intrinsic element types and fix `doc/lib/js/frameworks.md`**:
   - Under the recommended option: add additive, opt-in `@moq/watch/jsx` and `@moq/publish/jsx` subpaths (each shipping an empty runtime JS module beside its `.d.ts` so `esbuild` and bundlers resolve cleanly) declaring JSX `IntrinsicElements` for `<moq-watch>`, `<moq-watch-ui>`, `<moq-watch-support>`, `<moq-publish>`, `<moq-publish-ui>`, and `<moq-publish-support>`. Type **only** props that work identically both as pre-registration HTML attributes and as post-registration React 19 properties (keeping `delay?: "auto" | "instant"`, leaving `lookahead` and `stretch` off JSX types, using hyphenated `video-priority` / `audio-priority` / `catalog-format` / `echo-path`, and keeping `volume?: number` and `versions?: readonly string[]` verified across both paths). Update `js/common/smoke.ts` so the React-less smoke pass skips or separately tests the `/jsx` subpaths with `@types/react` installed, and add both type tests (`js/{watch,publish}/test-dts/`) and a mount test exercising every typed JSX prop before registration and again after registration.
   - Fix the React example in `doc/lib/js/frameworks.md:40-67` so shared/authenticated `Moq.Connection` omits the `url` attribute on `<moq-watch>` (only setting `el.connection = sharedConnection`), preserve and explain the ref-after-registration rule for `Duration` props (`delay`, `lookahead`, `stretch`), and add a concise **Bundlers (Vite, Next.js, Bun)** section covering `optimizeDeps: { exclude: ["@moq/libav"] }`, copying `node_modules/@moq/{watch,publish}/assets/*` + calling `assets()`, and the `HTTPS`/`localhost` secure-context rule for camera/mic and WebTransport.
3. **Verify**:
   - Run `just js fix`, `just api-diff --deny --changed=origin/main js`, `just js smoke`, `just check`, and `bun run --cwd doc check`.

Public API: additive (`MoqPublish.cameraError` and optional `@moq/watch/jsx` / `@moq/publish/jsx` subpaths, pending `## Waiting`). Wire: none.

## Waiting

- Maintainer: how should `MoqPublish.cameraError` (`js/publish/src/element.ts:219`, documented at `doc/lib/js/publish.md:40` but stripped by `@internal`) be resolved?
  - Expose `readonly cameraError: Getter<Error | undefined>` publicly in `0.22.x` (Recommended) - matches existing `doc/lib/js/publish.md:40` and `onCameraError` clearing `this.source = undefined` (`js/publish/src/element.ts:361-366`) while preventing external mutation of internal element state
  - Keep `cameraError` `@internal`, change `onCameraError` to keep the failed `Source.Camera` attached on `el.sources.video` instead of clearing `this.source = undefined`, and update `doc/lib/js/publish.md:40` to read `el.sources.video.peek()?.out.state` - avoids adding `cameraError` to `<moq-publish>`'s public surface, at the cost of changing element teardown behavior on camera denial
- Maintainer: should `@moq/watch` and `@moq/publish` ship opt-in `@moq/watch/jsx` and `@moq/publish/jsx` subpaths (empty JS module + `.d.ts`)?
  - Add opt-in `@moq/watch/jsx` and `@moq/publish/jsx` subpaths typing only props safe both pre- and post-registration (Recommended) - eliminates copy-pasted, drifting `moq-elements.d.ts` files in React/Next/Preact/Solid apps while keeping non-JSX users untouched
  - Keep JSX intrinsic types inline in `doc/lib/js/frameworks.md` (updated with pre-/post-registration-safe types and all UI/support elements) - zero new package export subpaths or `smoke.ts` special cases to maintain

## Related

- [Fix SSR, HMR, and strict-CSP crashes in @moq/browser, @moq/watch, and @moq/publish](/quest/0.22.0/js-ssr-hmr-csp-safety.md) - makes SSR and HMR safe for framework consumers
- [Guard insecure-context capture, surface @moq/publish audio errors, and clarify @moq/libav asset failures](/quest/0.22.0/js-publish-capture-and-libav-errors.md) - surfaces `@moq/libav` bundler guidance at runtime
- [Fix doc contradictions, add moq-tokio guide and crate READMEs, add entrypoint doc examples, and mark Session must_use](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md) - updates auth guidance in `doc/lib/js/{room,watch,publish}.md`
- [Design and land uniform Connection and Signal controls across js/{watch,publish,room}](/quest/0.23/js-connection-controls-spike.md) - `0.23` JS connection/controls API
