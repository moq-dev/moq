# [S] Expose MoqPublish.cameraError and fix framework JSX and bundler docs

## Goal

Reconcile the documented-but-`@internal` `MoqPublish.cameraError` property, fix the React authentication race in `doc/lib/js/frameworks.md`, update the inline TypeScript JSX intrinsic element snippet in `doc/lib/js/frameworks.md` to cover all elements with pre- and post-registration-safe props, and document zero-Nix Vite/Next.js/Bun bundler setup (including `@moq/libav` `optimizeDeps` exclusion and `assets()`).

Non-goals: adding new `@moq/{watch,publish}/jsx` package export subpaths (kept inline in `doc/lib/js/frameworks.md` to avoid empty-JS export ceremony and `smoke.ts` special cases); fixing SSR/HMR/CSP runtime crashes (owned by [js-ssr-hmr-csp-safety](/quest/0.22.0/js-ssr-hmr-csp-safety.md)); adding direct `Connection` props or writable `Signal` controls to `Player`/`Broadcast`/`Local` (owned by [js-connection-controls-spike](/quest/0.23/js-connection-controls-spike.md)); or rewriting `?jwt=` auth snippets in `doc/lib/js/{room,watch,publish}.md` (owned by [docs-and-api-examples](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md)).

## Plan

Decided 2026-12-26:
- Expose `readonly cameraError: Getter<Error | undefined>` publicly on `MoqPublish` in `0.22.x` (backed by a private `#cameraError` `Signal`), matching `doc/lib/js/publish.md:40` and `onCameraError` clearing `this.source = undefined` without letting callers mutate internal element state.
- Keep JSX intrinsic element declarations inline in `doc/lib/js/frameworks.md` (updated for all elements and pre-/post-registration-safe props) rather than adding empty-JS `@moq/watch/jsx` and `@moq/publish/jsx` package subpaths and React-specific `smoke.ts` plumbing.

Verified state on `main` (`0a97e9936f`):

1. **Documented property stripped from `.d.ts`**:
   - `doc/lib/js/publish.md:40` instructs consumers: *"If the camera fails to start, the element clears `source` and sets `cameraError`, so set `source` to `"camera"` again."*
   - `js/publish/src/element.ts:219` marks `readonly cameraError = new Signal<Error | undefined>(undefined)` as `/** @internal ... */`, so `stripInternal: true` (`js/tsconfig.json:11`) strips it from `dist/element.d.ts` and `js/publish/api/element.api.md`. Any TypeScript caller following the doc gets a compile error (`Property 'cameraError' does not exist on type 'MoqPublish'`).
2. **Broken React auth pattern and incomplete JSX declarations in `doc/lib/js/frameworks.md`**:
   - `doc/lib/js/frameworks.md:40-67` renders `<moq-watch ref={ref} url={url} ...>` while showing `// el.connection = sharedConnection;` inside `useEffect`. Passing `url` in JSX while attaching `el.connection` asynchronously in `useEffect` triggers an immediate unauthenticated dial to `url` on mount before `useEffect` executes.
   - `doc/lib/js/frameworks.md:72-93`'s manual `IntrinsicElements` snippet omits documented attributes on `<moq-watch>` (`captions`, `visible`, `backend`, `follow`, `mode`, `archive`, `volume`, `catalog-format`, `video-priority`, `audio-priority`, `versions`) and `<moq-publish>` (`idle`, `preview`, `backend`, `visible`, `announce`, `stats`, `versions`), and omits `<moq-watch-ui>`, `<moq-publish-ui>`, `<moq-watch-support>`, and `<moq-publish-support>`.
   - React 19 falls back to `setAttribute(name, '' + value)` before registration and assigns matching JS property setters after registration (`js/watch/src/element.ts:621,679,766,790,808`), so `Duration`-typed props (`lookahead`, `stretch`, non-keyword `delay`) must stay ref-only after `customElements.whenDefined` (keeping `delay?: "auto" | "instant"` in JSX) and hyphenated attributes (`video-priority`, `audio-priority`, `catalog-format`, `echo-path`) must stay hyphenated.
3. **Undocumented zero-Nix bundler requirements**:
   - `demo/web/vite.config.ts:35-38` requires `optimizeDeps: { exclude: ["@moq/libav"] }`, and `test/worklet/matrix.ts:106` notes that consumer bundlers move `@moq/libav` away from its worker and `.wasm` files so bundled apps must copy `node_modules/@moq/{watch,publish}/assets/*` and call `Watch.assets(...)` / `Publish.assets(...)` for fallback browsers. None of this appears in `doc/lib/js/frameworks.md`.

Implementation steps:

1. **Expose `MoqPublish.cameraError` as a read-only `Getter`**:
   - Change `js/publish/src/element.ts:219` to keep a private `#cameraError = new Signal<Error | undefined>(undefined)` and expose `readonly cameraError: Getter<Error | undefined> = this.#cameraError` publicly (keeping `<moq-publish-ui>` reading it cleanly without allowing external writes).
   - Add a unit test verifying `el.cameraError` populates on camera start failure and clears on retry, and update `js/publish/api/element.api.md` via `just js fix`.
2. **Fix `doc/lib/js/frameworks.md`**:
   - Fix the React example (`doc/lib/js/frameworks.md:40-67`) so shared/authenticated `Moq.Connection` omits the `url` attribute on `<moq-watch>` (only setting `el.connection = sharedConnection`).
   - Update the inline `IntrinsicElements` snippet (`doc/lib/js/frameworks.md:72-93`) to cover `<moq-watch>`, `<moq-watch-ui>`, `<moq-watch-support>`, `<moq-publish>`, `<moq-publish-ui>`, and `<moq-publish-support>` using only props safe both pre- and post-registration (`delay?: "auto" | "instant"`, hyphenated `video-priority` / `audio-priority` / `catalog-format` / `echo-path`, leaving `lookahead` and `stretch` ref-only after `customElements.whenDefined`).
   - Add a concise **Bundlers (Vite, Next.js, Bun)** section covering `optimizeDeps: { exclude: ["@moq/libav"] }`, copying `node_modules/@moq/{watch,publish}/assets/*` + calling `assets()`, and the `HTTPS`/`localhost` secure-context rule for camera/mic and WebTransport.
3. **Verify**:
   - Run `just js fix`, `just api-diff --deny --changed=origin/main js`, `just check`, and `bun run --cwd doc check`.

Public API: additive (`MoqPublish.cameraError: Getter<Error | undefined>`). Wire: none.

## Related

- [Fix SSR, HMR, and strict-CSP crashes in @moq/browser, @moq/watch, and @moq/publish](/quest/0.22.0/js-ssr-hmr-csp-safety.md) - makes SSR and HMR safe for framework consumers
- [Guard insecure-context capture, surface @moq/publish audio errors, and clarify @moq/libav asset failures](/quest/0.22.0/js-publish-capture-and-libav-errors.md) - surfaces `@moq/libav` bundler guidance at runtime
- [Fix doc contradictions, add moq-tokio guide and crate READMEs, add entrypoint doc examples, and mark Session must_use](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md) - updates auth guidance in `doc/lib/js/{room,watch,publish}.md`
- [Design and land uniform Connection and Signal controls across js/{watch,publish,room}](/quest/0.23/js-connection-controls-spike.md) - `0.23` JS connection/controls API
