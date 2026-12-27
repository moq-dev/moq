# [S] Fix JS IETF FETCH bugs (#14212) and SSR/CSP crashes (#14369)

## Goal

Fix two verified bugs in `#14212`'s JS IETF `FETCH` implementation (`js/net/src/ietf/`): a fast `TRACK_STATUS` refusal race in `learn()`, and peer-controlled unbounded upstream range fetches past the live edge. Also fix `#14369`'s SSR/CSP crashes and overhead: `ownerDocument.defaultView` null dereferences, per-mount stylesheet re-parsing, `container.ownerDocument` element creation, and the SSR `assets("")` validation bypass.

Non-goals: putting a fixed timeout on `FETCH_OK` (track requests deliberately use an untimed `Deadline()` per `js/net/src/util/deadline.ts:15-19` so cold two-hop `FindLast` reads are never cut off), removing `adoptCaptionStyles`'s O(1) document-identity check inside `tick` (needed for Document Picture-in-Picture container moves), adding new public APIs, or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ keep `#14212` and fix its concrete bugs cleanly in `0.22.0` (rather than untangling 6 subsequent touching commits) alongside `#14369`'s SSR/CSP fixes.

Verified bugs and fixes:

1. **JS IETF `FETCH` fixes (`#14212`, `js/net/src/ietf/{subscriber,fetch_serve,publisher}.ts`)**:
   - **Fast `TRACK_STATUS` refusal race (`subscriber.ts:1261-1316`, `broadcast.ts:486-494`)**: ensure concurrent fills queued for the track are accounted for before `learn()` concludes `learning.fetches === 0` after a fast `TRACK_STATUS` refusal (avoiding the microtask window before `#runFills` dequeues the first request).
   - **Unbounded upstream over-fetch past live edge (`fetch_serve.ts:71-104, 138-190`, `publisher.ts:2018-2049`)**: clamp or reject explicit `FETCH` end bounds against live `edge` *before* `findLast` calls `read(6n, 1_000_000_000n, "descending")` on a live sourced track, bounding peer-controlled upstream range requests per `AGENTS.md`.
   - Add deterministic unit tests in `js/net/src/ietf/` covering both scenarios.
2. **JS SSR/CSP fixes (`#14369`)**:
   - **Guard `ownerDocument.defaultView` across all 5 elements** (`js/watch/src/element.ts:490`, `js/watch/src/ui/element.ts:50`, `js/publish/src/element.ts:421`, `js/publish/src/ui/element.ts:41`, `js/watch/src/text/renderer.ts:380`): fall back safely when `defaultView` is `null` (frameless documents like `DOMParser` / `<template>.content`) instead of throwing `TypeError`. Also create `host` in `js/watch/src/text/renderer.ts:357` via `container.ownerDocument.createElement("div")`.
   - **Cache constructed `CSSStyleSheet` per `Window`** (e.g. `WeakMap<Window, CSSStyleSheet>` in a shared internal helper in `@moq/browser`, also deduplicating the 5x copy-pasted SSR `HTMLElement` shim) so repeated `connectedCallback()` remounts and caption document moves do not re-allocate and synchronously `replaceSync` stylesheets. Keep `adoptCaptionStyles`'s `styledDocument === host.ownerDocument` check so Document Picture-in-Picture container moves keep caption styling.
   - **Fix SSR `assets("")` sentinel (`js/browser/src/assets.ts:28-44`)**: validate relative SSR strings against a non-directory sentinel (`"https://assets.invalid/page"`) so `assets("")` fails immediately at SSR validation instead of throwing asynchronously in the browser.
   - Add regression tests for frameless-document construction, repeated mount caching, Document PiP caption container moves, and SSR `assets("")`.

Validation:

- Run `just js check`, `just js test`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: none. Wire: none.
