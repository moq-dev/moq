# [S] Remove DOM-only globals from @moq/net and @moq/qmux .d.ts and declare npm engines

## Goal

Remove DOM-only global type references (`WebTransport`, `WebTransportOptions`, `BufferSource`, and bare `WebSocket`) from `@moq/net` and `@moq/qmux` public `.d.ts` declarations so server-side Node, Bun, and Deno TypeScript projects using `"lib": ["ESNext"]` (without `"DOM"`) compile cleanly under `--skipLibCheck false`, declare `"engines": { "node": ">=22.0.0" }` on server-capable published `js/*/package.json` manifests, and enforce DOM-free type-checking in `js/common/smoke.ts`.

Non-goals: changing runtime behavior in browsers, Node, Bun, or Deno; fixing WebSocket error messages or `doc/lib/js/index.md` runtime floor prose (shipped in `0.22.0` by [#14358](https://github.com/moq-dev/moq/pull/14358)); or making browser-only `@moq/watch` and `@moq/publish` DOM-free.

## Plan

Decided 2026-12-26:
- Export a minimal structural `WebTransportLike` interface (including optional `readonly protocol?: string`) and inline the three standard `WebTransportOptions` fields on `WebTransportProps` so Node/Bun/Deno server TS projects compile cleanly under `"lib": ["ESNext"]` without `"DOM"` while fitting browser `WebTransport`, `@moq/web-transport`, and `@moq/qmux`.
- Declare `"engines": { "node": ">=22.0.0" }` on server-capable packages (`@moq/{net,qmux,clock,signals,auth,json,hang,msf}`) and leave browser-only packages (`@moq/{watch,publish,room,libav}`) without a direct `node` engine field.

Verified state on `main` (`0a97e9936f`):

1. **DOM-only globals break server-side TypeScript compilation**:
   - `doc/lib/js/index.md:8,64` documents `@moq/net` as running server-side in Node, Bun, and Deno, yet a standard server `tsconfig.json` (`"lib": ["ESNext"]`, `"types": ["node"]`, no `"DOM"`, such as `@tsconfig/node22`) fails `tsc` on 6 exported lines in `@moq/net` and 2 in `@moq/qmux`:
     - `js/net/api/index.api.md:17`: `Connection.certificateHash: (cert: BufferSource | string) => ...`
     - `js/net/api/index.Connection.api.md:18`: `AcceptProps.transport: WebTransport`
     - `js/net/api/index.Connection.api.md:31`: `CertificateHash.value: BufferSource | string`
     - `js/net/api/index.Connection.api.md:43`: `ConnectProps.transport?: WebTransport`
     - `js/net/api/index.Connection.api.md:146`: `WebTransportProps extends Omit<WebTransportOptions, "protocols" | "serverCertificateHashes">`
     - `js/net/api/index.Connection.api.md:148`: `WebTransportProps.serverCertificate?: BufferSource | string`
     - `js/qmux/api/index.api.md:63-64`: `Session` constructor and `Session.accept` accept `WebSocket | WebSocketLike | WebSocketStreamLike`; `js/qmux/src/web-socket-stream.ts:132-134` (added in `#12225`, commit `27b7a9adfc`) notes that platform `WebSocket` event handler types (`Event` / `MessageEvent` / `CloseEvent`) are currently too narrow for `WebSocketLike`'s `unknown` handler parameters under `strictFunctionTypes`, so bare `WebSocket` can only be removed once `WebSocketLike`'s handler signatures are loosened to admit platform `WebSocket` without casts.
   - `js/common/smoke.ts:20-34` runs `tsc` without `--lib`, which implicitly includes `DOM` and never caught the leak.
   - Even `js/net/src/connection/transport.ts:16` notes that DOM `WebTransport` lacks `protocol`, forcing internal casts anyway.
2. **Missing npm `"engines"` floors**:
   - Zero published `js/*/package.json` manifests set `"engines"`, allowing package managers to install `@moq/*` onto Node 20/21 where `Promise.withResolvers` and unflagged `globalThis.WebSocket` (both landed in Node 22.0) fail immediately at runtime.
   - Placed in `0.23` because `sh/api-diff/breaks.awk` classifies replacing interface member types in `.api.md` as breaking and `sh/api-diff/floors.py:5-7` classifies newly declared `engines` entries as a breaking floor bump.

Implementation steps:

1. **Replace DOM-only global types in `@moq/net` and `@moq/qmux`**:
   - In `js/net/src/connection/connect.ts` and `accept.ts`:
     - Replace `BufferSource` with `ArrayBufferView<ArrayBuffer> | ArrayBuffer` (matching DOM `BufferSource` exactly, keeping `SharedArrayBuffer`-backed views rejected at compile time so WebCrypto calls in `certificateHash` type-check without casts).
     - Inline the three standard `WebTransportOptions` fields (`allowPooling?: boolean`, `congestionControl?: "default" | "low-latency" | "throughput"`, `requireUnreliable?: boolean`) directly on `WebTransportProps` instead of `extends Omit<WebTransportOptions, ...>`.
     - Define and export a structural `WebTransportLike` interface matching the exact transport surface `js/net` uses (including optional `readonly protocol?: string`, `ready`, `closed`, `close`, `createBidirectionalStream`, `createUnidirectionalStream`, `incomingBidirectionalStreams`, `incomingUnidirectionalStreams`, `datagrams`, and optional `getStats`), and type `ConnectProps.transport` and `AcceptProps.transport` with it (browser `WebTransport`, `@moq/web-transport`, and `@moq/qmux` `Session` all satisfy it structurally).
   - In `js/qmux/src/web-socket-stream.ts` and `js/qmux/src/session.ts`: loosen `WebSocketLike`'s event handler properties (`onopen`, `onmessage`, `onerror`, `onclose`, e.g. with narrower event-object parameter shapes or bivariant handler typing) so platform `WebSocket` (DOM `WebSocket`, Node `undici` `WebSocket`, Deno `WebSocket`, and `ws`) is assignable to `WebSocketLike` under `strictFunctionTypes` without casts, proven by a compile-time type test preserving `#12225`; then drop the bare DOM `WebSocket` member from `Socket`, `Session` constructor, and `Session.accept`.
2. **Declare `"engines"` on server-capable `js/*/package.json` manifests**:
   - Add `"engines": { "node": ">=22.0.0" }` across server-capable published packages (`@moq/{net,qmux,clock,signals,auth,json,hang,msf}`), leaving browser-only packages (`@moq/{watch,publish,room,libav}`) without a direct `node` engine field, and update `js/common/package.ts` if needed so `dist/package.json` preserves `"engines"`.
3. **Add DOM-free smoke check to `js/common/smoke.ts`**:
   - Extend `js/common/smoke.ts` with a second `tsc` pass using `--lib ESNext --types node --skipLibCheck false` importing every server-capable published package (`@moq/{net,qmux,clock,signals,auth,json,hang,msf}`), so any future DOM-only global in their `.d.ts` fails `just js smoke` immediately.
4. **Verify**:
   - Add compile-time assignability tests in `js/qmux` (DOM/Node/Deno `WebSocket` -> `WebSocketLike`, preserving `#12225`) and `js/net` (DOM `WebTransport` + `@moq/qmux` `Session` -> `WebTransportLike`, rejecting `SharedArrayBuffer` views in `certificateHash`).
   - Update committed `js/{net,qmux}/api/*.api.md` via `just js fix`, document the type and engine changes in `MIGRATE.md`, mark the PR `!`, and run `just check` and `just js smoke`.

Public API: breaking in `0.23` (`@moq/net` / `@moq/qmux` `.d.ts` signatures drop DOM-only global names in favor of structural/ES types, and server-capable `js/*/package.json` files declare `"engines"`). Wire: none.

## Related

- [#14358](https://github.com/moq-dev/moq/pull/14358) - `0.22.0` error-detail and doc floor fixes
- [Audit public API](/quest/0.23/audit-api.md) - recurring `0.23` public API audit
