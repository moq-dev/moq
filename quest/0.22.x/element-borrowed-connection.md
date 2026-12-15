# [S] Let moq-watch and moq-publish borrow a page-owned connection

## Goal

`<moq-watch>` and `<moq-publish>` expose a settable `connection` property so a page can hand them a shared, page-owned `Moq.Connection` (for example one constructed with `new Moq.Connection({ url, tokens })` whose credentials renew across redials). While a borrowed connection is set, the element suspends its internal connection, reads its reactive connection handles from the borrowed connection, and never dials, mutates, or closes the borrowed connection; assigning `undefined` restores the element's internal connection. Also fix `doc/bin/relay/auth.md` so its description of `Expired` closes matches `Reload`'s reconnect behavior.

Non-goals: exposing `tokens` directly on the custom elements, adding an HTML attribute for `connection`, or changing `Moq.Connection` pooling semantics.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11957](https://github.com/moq-dev/moq/issues/11957)): ✅ settable `connection` property on both `<moq-watch>` and `<moq-publish>` + `doc/bin/relay/auth.md` fix (rejected: `<moq-watch>` only; exposing `tokens` directly on the element).

Guidance:

1. **`<moq-watch>` (`js/watch/src/element.ts`)**:
   - Replace `readonly connection: Moq.Connection` with a private `#internal: Moq.Connection` (closed on `this.signals` cleanup) plus a `#borrowed = new Signal<Moq.Connection | undefined>(undefined)` and getter/setter `get connection(): Moq.Connection` / `set connection(value: Moq.Connection | undefined)`.
   - Gate `#internal`'s `enabled` signal so it is disabled whenever `#borrowed` is set (ensuring the internal connection never dials while borrowed), and re-enabled according to `#enabled` when `#borrowed` returns to `undefined`.
   - Derive reactive `origin`, `viewers`, `probe`, and `sample` getters from the active connection (`#borrowed ?? #internal`) and pass them into `Player` and `Echo` so switching `el.connection` live rewires playback, viewer claims, and echo cleanly without leaking subscriptions.
   - Keep `url` and `versions` attributes/setters bound to `#internal` (never mutating a borrowed connection's `url`/`versions`, and never calling `close()` on a borrowed connection on disconnect or `el.close()`).
2. **`<moq-publish>` (`js/publish/src/element.ts`)**:
   - Apply the exact same `#internal` / `#borrowed` pattern and `get connection()` / `set connection(value: Moq.Connection | undefined)` accessor.
   - Derive reactive `origin`, `probe`, `sample`, and `allocator` getters from the active connection and wire them into `Broadcast`, `Video.Encoder`, and `Audio.Encoder`, suspending `#internal` while borrowed and never dialing, mutating, or closing the borrowed connection.
3. **Additive JS API diff (`sh/api-diff/breaks.awk` + `js/{watch,publish}/api/element.api.md`)**:
   - Replacing `readonly connection: Net.Connection;` with `get connection(): Net.Connection;` + `set connection(value: Net.Connection | undefined);` on `MoqWatch` / `MoqPublish` preserves every existing caller read and adds write capability, though TypeScript treats field-to-accessor changes as a subclass override break (TS2610). If updating `sh/api-diff/breaks.awk` (and `sh/api-diff/breaks.test.sh`) during `phase = "additive"`, keep any allowance narrowly scoped (or verify whether `just api-diff --deny js` needs a targeted rule rather than a blanket repo-wide rule for every class), and regenerate `js/watch/api/element.api.md` and `js/publish/api/element.api.md`.
4. **Docs (`doc/bin/relay/auth.md`)**:
   - Distinguish the two `Expired` cases to match `Reload` (`js/net/src/connection/reload.ts:708-726`, verified by `reload.test.ts:512`):
     - **Initial credential refusal (lines 91–93)**: an expired or rejected credential on the first dial before the URL is established still stops `Reload`'s reconnect loop (regardless of close code); updating `tokens` alone does not restart a stopped URL sequence.
     - **Expiry after admission (lines 108-109)**: once a session has been established, closing with `Expired` (when `expires` is reached) keeps retrying with backoff (since `#8618`) rather than stopping the reconnect loop, so a page-owned `Moq.Connection` with refreshed `tokens` recovers on redial, whereas a pooled URL with an expired `?jwt=` keeps failing redials with `0x18`.
5. **Tests**:
   - Add unit tests in `js/watch/src/element.test.ts` and `js/publish/src/element.test.ts` covering: setting a borrowed `Moq.Connection` before and after mount, verifying `#internal` never dials while borrowed, verifying disconnect/`close()` never closes the borrowed connection, swapping borrowed connections and resetting to `undefined`, and end-to-end token renewal + relay restart recovery with a shared `new Moq.Connection({ url, tokens })` driving multiple elements.

Public API: additive settable `connection` property on `MoqWatch` (`@moq/watch/element`) and `MoqPublish` (`@moq/publish/element`). Wire: none.

## Closes

- [#11957](https://github.com/moq-dev/moq/issues/11957)
