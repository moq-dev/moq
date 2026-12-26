# [S] Fix SSR, HMR, and strict-CSP crashes in @moq/browser, @moq/watch, and @moq/publish

## Goal

Make `@moq/browser`, `@moq/watch`, and `@moq/publish` safe to import under SSR and Web Workers, safe to re-evaluate under Vite HMR and Next.js Fast Refresh, and compliant with strict `style-src 'self'` Content Security Policies across `<moq-watch-ui>`, `<moq-publish-ui>`, and `<moq-watch>` captions.

Non-goals: adding new public APIs or changing wire behavior; modifying `js/publish/src/source/*` or `js/browser/src/libav.ts` (owned by [js-publish-capture-and-libav-errors](/quest/0.22.0/js-publish-capture-and-libav-errors.md)); or refactoring `@moq/watch` subpaths (owned by [watch-lazy-subpaths](/quest/0.22.x/watch-lazy-subpaths.md)).

## Plan

Verified state on `main` (`0a97e9936f`):

1. **Top-level SSR and Worker global crashes**:
   - `js/browser/src/hacks.ts:2,5,11`: evaluates `navigator.userAgent.toLowerCase()` at module top level without guarding `typeof navigator`, throwing `ReferenceError: navigator is not defined` when `@moq/watch`, `@moq/publish`, or `@moq/room` is imported in SSR runtimes without `navigator` (compare `js/net/src/connection/browser.ts:5`, which already uses `globalThis.navigator?.userAgent ?? ""`).
   - `js/browser/src/assets.ts:7`: `Directory.set(url)` calls `new URL(url, document.baseURI)` unconditionally, throwing `ReferenceError: document is not defined` whenever `Watch.assets("/moq/")` or `Publish.assets("https://...")` is called at module top level in a Next.js `"use client"` file (which SSR still evaluates on the server) or inside a Web Worker.
   - All six custom-element modules inherit from `HTMLElement` at module top level (`js/watch/src/element.ts:178`, `js/watch/src/ui/element.ts:32`, `js/publish/src/element.ts:145`, `js/publish/src/ui/element.ts:23`, and `js/ui/src/support.ts:54` which both `support/element.ts` entrypoints extend), throwing `ReferenceError: HTMLElement is not defined` on static SSR import before `customElements.define` is reached.
2. **Vite HMR / Next.js Fast Refresh / duplicate-bundle crashes**:
   - All six custom-element entrypoints call `customElements.define(...)` unconditionally without checking `typeof customElements !== "undefined"` or `!customElements.get(name)`:
     - `js/watch/src/element.ts:897` (`moq-watch`)
     - `js/watch/src/ui/element.ts:224` (`moq-watch-ui`)
     - `js/watch/src/support/element.ts:52` (`moq-watch-support`)
     - `js/publish/src/element.ts:866` (`moq-publish`)
     - `js/publish/src/ui/element.ts:149` (`moq-publish-ui`)
     - `js/publish/src/support/element.ts:38` (`moq-publish-support`)
   - Re-evaluating any module during HMR, Fast Refresh, or duplicate bundling throws `NotSupportedError` (forcing `demo/web/vite.config.ts:32-34` to set `hmr: false`).
3. **Strict CSP `style-src 'self'` violations**:
   - `<moq-watch>` (`js/watch/src/element.ts:477-480`) and `<moq-publish>` (`js/publish/src/element.ts:415-423`) deliberately use Constructable Stylesheets (`new view.CSSStyleSheet()` + `adoptedStyleSheets`) so pages with strict CSP (`style-src 'self'`, no `'unsafe-inline'`) work.
   - However, `<moq-watch-ui>` (`js/watch/src/ui/element.ts:42-44`), `<moq-publish-ui>` (`js/publish/src/ui/element.ts:33-35`), and `<moq-watch>` captions (`js/watch/src/text/renderer.ts:375-378`) still inject inline `<style>` tags via `document.createElement("style")`, which strict CSP refuses.

Implementation steps:

1. **Guard browser globals for SSR and Workers**:
   - In `js/browser/src/hacks.ts`, read `const ua = (globalThis.navigator?.userAgent ?? "").toLowerCase();` before deriving `isChrome`, `isFirefox`, and `isSafari`.
   - In `js/browser/src/assets.ts`, update `Directory` so `set(url)` works without `document`:
     - Resolve against `globalThis.document?.baseURI ?? globalThis.location?.href` when present.
     - When neither exists (SSR), validate absolute `URL`/URL strings directly (`new URL(url)`), and validate relative paths against a synthetic base (`new URL(url, "https://assets.invalid/")`) while preserving the relative string to resolve lazily against `document.baseURI` / `location.href` when `Directory.url` is read in the browser, keeping the trailing-`/` and no-query/fragment invariant intact.
2. **Make custom-element classes and registration SSR-safe and idempotent**:
   - In all five `extends HTMLElement` declarations (`js/watch/src/element.ts:178`, `js/watch/src/ui/element.ts:32`, `js/publish/src/element.ts:145`, `js/publish/src/ui/element.ts:23`, and `js/ui/src/support.ts:54` for both `support/element.ts` entrypoints), extend a guarded base (`const BaseElement = globalThis.HTMLElement ?? (class {} as typeof HTMLElement);`, shared from `@moq/browser` if clean, keeping TypeScript's public class declarations extending `HTMLElement` so `.api.md` stays unchanged) so static module import never throws `ReferenceError: HTMLElement is not defined` during SSR.
   - Guard all six `customElements.define(name, Class)` calls with `if (typeof customElements !== "undefined" && !customElements.get(name)) customElements.define(name, Class);`.
3. **Adopt Constructable Stylesheets in UI wrappers and captions**:
   - In `js/watch/src/ui/element.ts` and `js/publish/src/ui/element.ts`, adopt the stylesheet on `this.#root` via `new view.CSSStyleSheet()` + `sheet.replaceSync(styles)` + `this.#root.adoptedStyleSheets` in `connectedCallback()` (matching `js/watch/src/element.ts:477-480`, per mount so a sheet always belongs to its current document).
   - In `js/watch/src/text/renderer.ts:374-379`, host the caption overlay inside a renderer-owned open `ShadowRoot` (`host.attachShadow({ mode: "open" })`) with `OVERLAY_CSS` adopted on that shadow root via `CSSStyleSheet` + `adoptedStyleSheets` (so styling travels automatically with `container` even if `container` starts detached or is reparented, without injecting `<style>`). If `media-captions`'s `CaptionsRenderer` requires light DOM, track the container's current root and re-adopt on mount/reconnect as `<moq-publish>` does (`js/publish/src/element.ts:413-425`).
4. **Verify**:
   - Add unit tests covering: (a) dynamically importing `@moq/browser/hacks`, `@moq/browser/assets`, and all six custom-element entrypoints (`@moq/watch/{element,ui,support/element}`, `@moq/publish/{element,ui,support/element}`) with `HTMLElement`, `customElements`, `navigator`, and `document` undefined, including `Directory.set("/moq/")` during SSR followed by `Directory.url` resolution once `document.baseURI` is present; (b) re-running custom-element registration without throwing; and (c) `<moq-watch-ui>`, `<moq-publish-ui>`, and caption rendering (including a detached container attached after captions start) under a strict `style-src 'self'` CSP check with zero `<style>` elements inserted.
   - Run `just check` and `just api-diff --deny --changed=origin/main js`.

Public API: none. Wire: none.

## Related

- [Guard insecure-context capture, surface @moq/publish audio errors, and clarify @moq/libav asset failures](/quest/0.22.0/js-publish-capture-and-libav-errors.md) - companion browser consumer-DX fixes
- [Expose MoqPublish.cameraError, ship framework JSX types, and document bundler asset setup](/quest/0.22.x/js-publish-camera-error-and-framework-dx.md) - framework integration guide and JSX types
